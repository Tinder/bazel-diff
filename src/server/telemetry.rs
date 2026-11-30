use anyhow::{ensure, Context, Result};
use opentelemetry::metrics::{Counter, Histogram, Meter, MeterProvider as _};
use opentelemetry::propagation::{Extractor, TextMapPropagator as _};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{Key, KeyValue};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use std::{env, time::Instant};
use tiny_http::{Header, Method, Request};
use tracing::field::Empty;
use tracing::{Dispatch, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::{filter::filter_fn, prelude::*};
use url::Url;

const SERVICE: &str = "bazel-diff";
const HTTP_ROUTE: &str = "http.route";
const HTTP_METHOD: &str = "http.request.method";
const HTTP_STATUS: &str = "http.response.status_code";

struct Endpoints {
    traces: Option<Url>,
    metrics: Option<Url>,
    logs: Option<Url>,
}

impl Endpoints {
    fn from_config(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let get = |key: &str| get(key).filter(|value| !value.is_empty());
        if get("OTEL_SDK_DISABLED").is_some_and(|value| value.eq_ignore_ascii_case("true")) {
            return Ok(None);
        }
        let common = get("OTEL_EXPORTER_OTLP_ENDPOINT");
        let endpoint = |signal: &str, path: &str| -> Result<Option<Url>> {
            let specific_var = format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT");
            let specific = get(&specific_var);
            let Some(raw) = specific.as_ref().or(common.as_ref()) else {
                return Ok(None);
            };
            let protocol_var = format!("OTEL_EXPORTER_OTLP_{signal}_PROTOCOL");
            let protocol = get(&protocol_var).or_else(|| get("OTEL_EXPORTER_OTLP_PROTOCOL"));
            ensure!(
                protocol.is_none_or(|value| value == "http/protobuf"),
                "OTLP {signal} export supports only the http/protobuf protocol"
            );
            let source = if specific.is_some() {
                &specific_var
            } else {
                "OTEL_EXPORTER_OTLP_ENDPOINT"
            };
            // Report the variable, not its value, which may contain secrets.
            let mut url = Url::parse(raw).with_context(|| format!("invalid {source}"))?;
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.host().is_some(),
                "{source} must be an HTTP or HTTPS URL"
            );
            if specific.is_none() {
                url.set_path(&format!("{}/{path}", url.path().trim_end_matches('/')));
            }
            Ok(Some(url))
        };
        let endpoints = Self {
            traces: endpoint("TRACES", "v1/traces")?,
            metrics: endpoint("METRICS", "v1/metrics")?,
            logs: endpoint("LOGS", "v1/logs")?,
        };
        Ok(
            (endpoints.traces.is_some() || endpoints.metrics.is_some() || endpoints.logs.is_some())
                .then_some(endpoints),
        )
    }
}

pub(super) struct Telemetry {
    dispatch: Dispatch,
    traces: Option<SdkTracerProvider>,
    metrics: Option<SdkMeterProvider>,
    logs: Option<SdkLoggerProvider>,
    requests: Option<RequestMetrics>,
}

#[derive(Clone)]
pub(super) struct RequestInstrumentation {
    pub(super) dispatch: Dispatch,
    metrics: Option<RequestMetrics>,
    propagate_traces: bool,
}

impl Telemetry {
    pub(super) fn from_env() -> Result<Option<Self>> {
        Endpoints::from_config(|key| env::var(key).ok())?
            .map(Self::new)
            .transpose()
    }

    fn new(endpoints: Endpoints) -> Result<Self> {
        let resource = Resource::builder();
        // OTEL_SERVICE_NAME takes precedence over service.name in OTEL_RESOURCE_ATTRIBUTES.
        let explicit_name = env::var("OTEL_SERVICE_NAME").ok().filter(|s| !s.is_empty());
        let detected = Resource::builder().build().get(&Key::new("service.name"));
        let service_name = explicit_name
            .map(opentelemetry::Value::from)
            .or(detected.filter(|name| name != &"unknown_service".into()))
            .unwrap_or_else(|| SERVICE.into());
        let resource = resource
            .with_service_name(service_name)
            .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
            .build();
        let traces = if let Some(endpoint) = endpoints.traces {
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_endpoint(endpoint.as_str())
                .build()
                .context("failed to configure OTLP trace export")?;
            Some(
                SdkTracerProvider::builder()
                    .with_resource(resource.clone())
                    .with_batch_exporter(exporter)
                    .build(),
            )
        } else {
            None
        };
        let metrics = if let Some(endpoint) = endpoints.metrics {
            let exporter = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_endpoint(endpoint.as_str())
                .build()
                .context("failed to configure OTLP metric export")?;
            Some(
                SdkMeterProvider::builder()
                    .with_resource(resource.clone())
                    .with_reader(PeriodicReader::builder(exporter).build())
                    .build(),
            )
        } else {
            None
        };
        let logs = if let Some(endpoint) = endpoints.logs {
            let exporter = opentelemetry_otlp::LogExporter::builder()
                .with_http()
                .with_endpoint(endpoint.as_str())
                .build()
                .context("failed to configure OTLP log export")?;
            Some(
                SdkLoggerProvider::builder()
                    .with_resource(resource)
                    .with_batch_exporter(exporter)
                    .build(),
            )
        } else {
            None
        };
        // Do not export dependency or exporter-internal events. Besides avoiding arbitrary
        // third-party fields, this prevents errors from feeding back into the log exporter.
        let service_filter = || filter_fn(|meta| meta.target().starts_with("bazel_diff::server"));
        let dispatch = Dispatch::new(
            tracing_subscriber::registry()
                .with(traces.as_ref().map(|provider| {
                    tracing_opentelemetry::layer()
                        .with_tracer(provider.tracer(SERVICE))
                        .with_location(false)
                        .with_filter(filter_fn(|meta| {
                            meta.is_span() && meta.target().starts_with("bazel_diff::server")
                        }))
                }))
                .with(logs.as_ref().map(|provider| {
                    OpenTelemetryTracingBridge::new(provider).with_filter(service_filter())
                })),
        );
        let requests = metrics.as_ref().map(|provider| {
            let meter = provider.meter(SERVICE);
            RequestMetrics {
                count: meter.u64_counter("bazel_diff.http.server.requests").build(),
                duration: meter
                    .f64_histogram("http.server.request.duration")
                    .with_unit("s")
                    .with_boundaries(vec![
                        0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 10.0,
                        30.0, 60.0, 120.0,
                    ])
                    .build(),
            }
        });
        Ok(Self {
            dispatch,
            traces,
            metrics,
            logs,
            requests,
        })
    }

    pub(super) fn dispatch(&self) -> &Dispatch {
        &self.dispatch
    }

    pub(super) fn meter(&self) -> Option<Meter> {
        self.metrics
            .as_ref()
            .map(|provider| provider.meter(SERVICE))
    }

    pub(super) fn requests(&self) -> RequestInstrumentation {
        RequestInstrumentation {
            dispatch: self.dispatch.clone(),
            metrics: self.requests.clone(),
            propagate_traces: self.traces.is_some(),
        }
    }
}

impl RequestInstrumentation {
    pub(super) fn request(
        &self,
        request: &Request,
        route: Option<&'static str>,
    ) -> RequestTelemetry<'_> {
        let method = match request.method() {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Head => "HEAD",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Connect => "CONNECT",
            Method::Options => "OPTIONS",
            Method::Trace => "TRACE",
            Method::Patch => "PATCH",
            Method::NonStandard(_) => "_OTHER",
        };
        let span = tracing::info_span!(
            "http.request",
            otel.name = %route.map_or_else(|| method.to_owned(), |route| format!("{method} {route}")),
            otel.kind = "server",
            otel.status_code = Empty,
            http.request.method = method,
            http.route = route,
            http.response.status_code = Empty,
            error.type = Empty,
        );
        if self.propagate_traces {
            let parent = TraceContextPropagator::new().extract(&RequestHeaders(request.headers()));
            let _ = span.set_parent(parent);
        }
        RequestTelemetry {
            span,
            metrics: self.metrics.as_ref(),
            method,
            route,
            started: Instant::now(),
        }
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        if let Some(provider) = &self.traces {
            if let Err(error) = provider.shutdown() {
                eprintln!("[Warn] failed to shut down OTLP trace export: {error}");
            }
        }
        if let Some(provider) = &self.metrics {
            if let Err(error) = provider.shutdown() {
                eprintln!("[Warn] failed to shut down OTLP metric export: {error}");
            }
        }
        if let Some(provider) = &self.logs {
            if let Err(error) = provider.shutdown() {
                eprintln!("[Warn] failed to shut down OTLP log export: {error}");
            }
        }
    }
}

struct RequestHeaders<'a>(&'a [Header]);

impl Extractor for RequestHeaders<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|header| header.field.as_str().as_str().eq_ignore_ascii_case(key))
            .map(|header| header.value.as_str())
    }

    fn keys(&self) -> Vec<&str> {
        self.0
            .iter()
            .map(|header| header.field.as_str().as_str())
            .collect()
    }
}

#[derive(Clone)]
struct RequestMetrics {
    count: Counter<u64>,
    duration: Histogram<f64>,
}

pub(super) struct RequestTelemetry<'a> {
    pub(super) span: Span,
    metrics: Option<&'a RequestMetrics>,
    method: &'static str,
    route: Option<&'static str>,
    started: Instant,
}

impl RequestTelemetry<'_> {
    pub(super) fn finish(&self, status: Option<u16>) {
        let elapsed = self.started.elapsed().as_secs_f64();
        self.span.record(HTTP_STATUS, status);
        if status.is_none_or(|status| status >= 500) {
            self.span.record("otel.status_code", "ERROR");
        }
        if status.is_none() {
            self.span.record("error.type", "response_error");
        }
        if let Some(metrics) = self.metrics {
            let mut attributes = vec![KeyValue::new(HTTP_METHOD, self.method)];
            if let Some(route) = self.route {
                attributes.push(KeyValue::new(HTTP_ROUTE, route));
            }
            if let Some(status) = status {
                attributes.push(KeyValue::new(HTTP_STATUS, i64::from(status)));
                if status >= 500 {
                    attributes.push(KeyValue::new("error.type", status.to_string()));
                }
            } else {
                attributes.push(KeyValue::new("error.type", "response_error"));
            }
            metrics.count.add(1, &attributes);
            metrics.duration.record(elapsed, &attributes);
        }
        let quiet = matches!(
            self.route,
            Some("/health" | "/metrics" | "/metrics/prometheus")
        );
        if status.is_none_or(|status| status >= 500) {
            tracing::warn!(
                http.request.method = self.method,
                http.route = self.route,
                http.response.status_code = status,
                duration_seconds = elapsed,
                "HTTP request failed"
            );
        } else if !quiet || status.is_some_and(|status| status >= 400) {
            tracing::info!(
                http.request.method = self.method,
                http.route = self.route,
                http.response.status_code = status,
                duration_seconds = elapsed,
                "HTTP request completed"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;
    use tiny_http::{Response, Server};

    #[test]
    fn endpoint_selection_is_opt_in_and_supports_signal_overrides() {
        let settings = |key: &str| match key {
            "OTEL_EXPORTER_OTLP_ENDPOINT" => Some("http://localhost:4318/proxy/".into()),
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT" => Some("https://logs.example/export".into()),
            _ => None,
        };
        assert!(Endpoints::from_config(|_| None).unwrap().is_none());
        assert!(Endpoints::from_config(|key| match key {
            "OTEL_SDK_DISABLED" => Some("true".into()),
            _ => settings(key),
        })
        .unwrap()
        .is_none());
        assert!(Endpoints::from_config(|key| match key {
            "OTEL_EXPORTER_OTLP_PROTOCOL" => Some("grpc".into()),
            _ => settings(key),
        })
        .is_err());
        let endpoints = Endpoints::from_config(settings).unwrap().unwrap();
        assert_eq!(endpoints.traces.unwrap().path(), "/proxy/v1/traces");
        assert_eq!(endpoints.metrics.unwrap().path(), "/proxy/v1/metrics");
        assert_eq!(endpoints.logs.unwrap().path(), "/export");
        let only_logs = Endpoints::from_config(|key| {
            (key == "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").then(|| "http://localhost:4318/".into())
        })
        .unwrap()
        .unwrap();
        assert!(only_logs.traces.is_none() && only_logs.metrics.is_none());
        assert_eq!(only_logs.logs.unwrap().path(), "/");
    }

    #[test]
    fn shutdown_exports_correlated_logs_metrics_and_traces() {
        let collector = Server::http("127.0.0.1:0").unwrap();
        let address = collector.server_addr();
        let receiver = thread::spawn(move || {
            let mut exports = std::collections::HashMap::new();
            while exports.len() < 3 {
                let mut request = collector
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                let mut body = Vec::new();
                request.as_reader().read_to_end(&mut body).unwrap();
                exports
                    .entry(request.url().to_owned())
                    .or_insert_with(Vec::new)
                    .extend(body);
                request.respond(Response::empty(200)).unwrap();
            }
            exports
        });
        let endpoints = Endpoints::from_config(|key| {
            (key == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| format!("http://{address}"))
        })
        .unwrap()
        .unwrap();
        let telemetry = Telemetry::new(endpoints).unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/impacted_targets?from=private-revision",
            server.server_addr()
        );
        let client = thread::spawn(move || {
            attohttpc::get(url)
                .header(
                    "Traceparent",
                    "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
                )
                .send()
                .unwrap()
        });
        let request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let instrumentation = telemetry.requests();
        tracing::dispatcher::with_default(&instrumentation.dispatch, || {
            let request_telemetry = instrumentation.request(&request, Some("/impacted_targets"));
            let _entered = request_telemetry.span.enter();
            request.respond(Response::empty(400)).unwrap();
            request_telemetry.finish(Some(400));
        });
        assert_eq!(client.join().unwrap().status().as_u16(), 400);
        drop(telemetry);
        let exports = receiver.join().unwrap();
        let contains = |signal: &str, needle: &[u8]| {
            exports[signal]
                .windows(needle.len())
                .any(|window| window == needle)
        };
        let trace_id = 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef_u128.to_be_bytes();
        assert!(contains("/v1/traces", &trace_id));
        assert!(contains("/v1/logs", &trace_id));
        assert!(contains("/v1/logs", b"HTTP request completed"));
        assert!(contains("/v1/metrics", b"http.server.request.duration"));
        assert!(exports
            .keys()
            .all(|signal| !contains(signal, b"private-revision")));
    }
}
