//! Temporary S3 credentials from a container credentials endpoint: EKS Pod Identity
//! (`AWS_CONTAINER_CREDENTIALS_FULL_URI`) or ECS task roles (`AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`).
//!
//! `aws-creds` reads the ECS endpoint only, sends no authorization token, and lets the
//! credentials lapse before replacing them, so the S3 tier fetches them here and renews them
//! [`RENEWAL_MARGIN`](crate::web_identity::RENEWAL_MARGIN) before they expire.

use crate::web_identity::{CredentialSessions, Session, SessionCache};
use anyhow::{bail, Context, Result};
use s3::creds::{Credentials, Rfc3339OffsetDateTime};
use serde::Deserialize;
use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;
use url::{Host, Url};

/// Where ECS serves `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`.
const ECS_ENDPOINT: &str = "http://169.254.170.2";
/// Link-local agents that may serve credentials over plain HTTP besides loopback, as the AWS SDKs
/// allow: the ECS agent and the EKS Pod Identity agent (IPv4 and IPv6).
const CONTAINER_AGENT_HOSTS: [&str; 3] = ["169.254.170.2", "169.254.170.23", "fd00:ec2::23"];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the authorization header of each credentials request comes from.
pub enum Authorization {
    None,
    /// `AWS_CONTAINER_AUTHORIZATION_TOKEN`.
    Token(String),
    /// `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, read on every request because kubelet rotates
    /// the projected token behind it.
    TokenFile(PathBuf),
}

/// Fetches credentials from a container credentials endpoint and reuses them until
/// [`RENEWAL_MARGIN`](crate::web_identity::RENEWAL_MARGIN) before they expire.
pub struct ContainerCredentials {
    uri: Url,
    authorization: Authorization,
    http: attohttpc::Session,
    current: SessionCache,
}

impl ContainerCredentials {
    /// Reads the endpoint and its authorization from the environment as the AWS SDKs do, or
    /// `None` when no container credentials endpoint is configured.
    pub fn from_env() -> Result<Option<Self>> {
        let uri = match (
            std::env::var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
            std::env::var("AWS_CONTAINER_CREDENTIALS_FULL_URI"),
        ) {
            (Ok(relative), _) => format!("{ECS_ENDPOINT}{relative}"),
            (_, Ok(full)) => full,
            _ => return Ok(None),
        };
        let authorization = match (
            std::env::var_os("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"),
            std::env::var("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
        ) {
            (Some(file), _) => Authorization::TokenFile(file.into()),
            (None, Ok(token)) => Authorization::Token(token),
            _ => Authorization::None,
        };
        Self::new(&uri, authorization).map(Some)
    }

    pub fn new(uri: &str, authorization: Authorization) -> Result<Self> {
        let uri = Url::parse(uri)
            .with_context(|| format!("invalid container credentials URI {uri:?}"))?;
        if !is_allowed_endpoint(&uri) {
            bail!(
                "container credentials URI must be https, loopback or a container agent address: {uri}"
            );
        }
        let mut http = attohttpc::Session::new();
        http.connect_timeout(CONNECT_TIMEOUT);
        http.read_timeout(READ_TIMEOUT);
        // The authorization token travels in a header; a redirect would replay it elsewhere.
        http.follow_redirects(false);
        Ok(Self {
            uri,
            authorization,
            http,
            current: SessionCache::default(),
        })
    }

    fn fetch(&self) -> Result<Session> {
        let mut request = self.http.get(self.uri.as_str());
        match &self.authorization {
            Authorization::None => {}
            Authorization::Token(token) => {
                request = request.header(attohttpc::header::AUTHORIZATION, token.trim());
            }
            Authorization::TokenFile(path) => {
                let token = fs::read_to_string(path).with_context(|| {
                    format!(
                        "failed to read the container authorization token {}",
                        path.display()
                    )
                })?;
                request = request.header(attohttpc::header::AUTHORIZATION, token.trim());
            }
        }
        let response = request.send().with_context(|| {
            format!(
                "failed to reach the container credentials endpoint {}",
                self.uri
            )
        })?;
        let status = response.status();
        let body = response.text().unwrap_or_default();
        if !status.is_success() {
            bail!(
                "container credentials endpoint {} refused: HTTP {} {}",
                self.uri,
                status.as_u16(),
                body.trim()
            );
        }
        parse_session(&body)
    }
}

impl CredentialSessions for ContainerCredentials {
    fn credentials(&self) -> Result<Credentials> {
        self.current.credentials(|| self.fetch())
    }
}

/// Whether the token may be sent to `uri`: over https anywhere, or over http only to loopback and
/// the ECS and EKS agents, the same rule the AWS SDKs apply.
fn is_allowed_endpoint(uri: &Url) -> bool {
    match (uri.scheme(), uri.host()) {
        ("https", Some(_)) => true,
        ("http", Some(Host::Domain(domain))) => domain == "localhost",
        ("http", Some(Host::Ipv4(ip))) => is_agent_or_loopback(ip.into()),
        ("http", Some(Host::Ipv6(ip))) => is_agent_or_loopback(ip.into()),
        _ => false,
    }
}

fn is_agent_or_loopback(ip: IpAddr) -> bool {
    ip.is_loopback()
        || CONTAINER_AGENT_HOSTS
            .iter()
            .any(|agent| agent.parse() == Ok(ip))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerCredentialsResponse {
    access_key_id: String,
    secret_access_key: String,
    #[serde(default)]
    token: Option<String>,
    expiration: Rfc3339OffsetDateTime,
}

fn parse_session(body: &str) -> Result<Session> {
    let response: ContainerCredentialsResponse = serde_json::from_str(body)
        .context("the container credentials endpoint answered without credentials")?;
    Ok(Session::new(
        response.access_key_id,
        response.secret_access_key,
        response.token,
        &response.expiration,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use tiny_http::{Response, Server, StatusCode};

    const FAR_FUTURE: &str = "2999-01-01T00:00:00Z";
    const PAST: &str = "2000-01-01T00:00:00Z";
    const CREDENTIALS_PATH: &str = "/v1/credentials";

    fn answer(access_key: &str, expiration: &str) -> String {
        format!(
            r#"{{"AccessKeyId":"{access_key}","SecretAccessKey":"secret-{access_key}","Token":"token-{access_key}","AccountId":"123456789012","Expiration":"{expiration}"}}"#
        )
    }

    /// A local credentials endpoint that answers each request with the next of `responses` and
    /// reports the `Authorization` header it was sent.
    fn endpoint_with_responses(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        mpsc::Receiver<Option<String>>,
        thread::JoinHandle<()>,
    ) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let uri = format!(
            "http://{}{CREDENTIALS_PATH}",
            server.server_addr().to_ip().unwrap()
        );
        let (sender, receiver) = mpsc::channel();
        let handle = thread::spawn(move || {
            for (status, body) in responses {
                let request = server.recv().unwrap();
                assert_eq!(request.url(), CREDENTIALS_PATH);
                let authorization = request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("Authorization"))
                    .map(|header| header.value.to_string());
                sender.send(authorization).unwrap();
                request
                    .respond(Response::from_string(body).with_status_code(StatusCode(status)))
                    .unwrap();
            }
        });
        (uri, receiver, handle)
    }

    #[test]
    fn fetches_credentials_with_the_token_file_and_rereads_it_on_renewal() {
        let (uri, authorizations, handle) = endpoint_with_responses(vec![
            (200, answer("first", PAST)),
            (200, answer("second", FAR_FUTURE)),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        fs::write(&token_file, "old-token\n").unwrap();
        let source =
            ContainerCredentials::new(&uri, Authorization::TokenFile(token_file.clone())).unwrap();

        let first = source.credentials().unwrap();
        fs::write(&token_file, "rotated-token").unwrap();
        let renewed = source.credentials().unwrap();

        handle.join().unwrap();
        let sent: Vec<Option<String>> = authorizations.try_iter().collect();
        assert_eq!(
            sent,
            [
                Some("old-token".to_owned()),
                Some("rotated-token".to_owned())
            ]
        );
        assert_eq!(first.access_key.as_deref(), Some("first"));
        assert_eq!(renewed.access_key.as_deref(), Some("second"));
        assert_eq!(renewed.secret_key.as_deref(), Some("secret-second"));
        assert_eq!(renewed.session_token.as_deref(), Some("token-second"));
        assert_eq!(renewed.expiration, None);
    }

    #[test]
    fn reuses_credentials_that_are_not_close_to_expiry() {
        let (uri, authorizations, handle) =
            endpoint_with_responses(vec![(200, answer("first", FAR_FUTURE))]);
        let source = ContainerCredentials::new(&uri, Authorization::None).unwrap();

        let first = source.credentials().unwrap();
        let second = source.credentials().unwrap();

        handle.join().unwrap();
        assert_eq!(authorizations.try_iter().collect::<Vec<_>>(), [None]);
        assert_eq!(first, second);
    }

    #[test]
    fn reports_a_refusal_with_the_status_and_body() {
        let (uri, _authorizations, handle) =
            endpoint_with_responses(vec![(401, "invalid token".to_owned())]);
        let source =
            ContainerCredentials::new(&uri, Authorization::Token("stale".to_owned())).unwrap();

        let error = format!("{:#}", source.credentials().unwrap_err());

        handle.join().unwrap();
        assert!(error.contains("HTTP 401"), "{error}");
        assert!(error.contains("invalid token"), "{error}");
    }

    #[test]
    fn reports_an_answer_without_credentials() {
        assert!(parse_session(r#"{"Code":"Failure"}"#).is_err());
    }

    #[test]
    fn sends_the_token_only_to_https_loopback_or_container_agents() {
        for (uri, allowed) in [
            ("http://169.254.170.23/v1/credentials", true),
            ("http://[fd00:ec2::23]/v1/credentials", true),
            ("http://169.254.170.2/v2/credentials/id", true),
            ("http://127.0.0.1:8080/creds", true),
            ("http://[::1]/creds", true),
            ("http://localhost/creds", true),
            ("https://creds.example.com/", true),
            ("http://creds.example.com/", false),
            ("http://169.254.169.254/latest", false),
            ("ftp://127.0.0.1/", false),
        ] {
            assert_eq!(
                ContainerCredentials::new(uri, Authorization::None).is_ok(),
                allowed,
                "{uri}"
            );
        }
    }
}
