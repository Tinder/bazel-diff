use crate::bazel::{target_name, BazelOptions};
use crate::model::{impacted_targets, HashFileData};
use crate::proto::blaze_query::Target;
use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug, Eq, PartialEq)]
struct Module {
    name: String,
    version: String,
}

fn parse_modules(json: &str) -> BTreeMap<String, Module> {
    fn walk(value: &Value, modules: &mut BTreeMap<String, Module>) {
        let Some(object) = value.as_object() else {
            return;
        };
        if let (Some(key), Some(name), Some(version), Some(_apparent)) = (
            object.get("key").and_then(Value::as_str),
            object.get("name").and_then(Value::as_str),
            object.get("version").and_then(Value::as_str),
            object.get("apparentName").and_then(Value::as_str),
        ) {
            if !name.is_empty() {
                modules.insert(
                    key.to_owned(),
                    Module {
                        name: name.to_owned(),
                        version: version.to_owned(),
                    },
                );
            }
        }
        if let Some(dependencies) = object.get("dependencies").and_then(Value::as_array) {
            for dependency in dependencies {
                walk(dependency, modules);
            }
        }
    }

    let start = json.find('{').unwrap_or(json.len());
    let Ok(value) = serde_json::from_str::<Value>(&json[start..]) else {
        return BTreeMap::new();
    };
    let mut modules = BTreeMap::new();
    walk(&value, &mut modules);
    modules
}

/// A complete successful producer answer must also be a usable snapshot for this module model.
/// Ordinary comparisons keep their historical tolerance for missing or malformed metadata.
pub(crate) fn usable_module_graph(json: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return false;
    };
    value.get("key").and_then(Value::as_str) == Some("<root>")
        && value.get("root").and_then(Value::as_bool) == Some(true)
        && ["dependencies", "indirectDependencies", "cycles"]
            .iter()
            .all(|field| value.get(*field).is_some_and(Value::is_array))
        && parse_modules(json).contains_key("<root>")
}

fn changed_modules(from: &str, to: &str) -> BTreeSet<String> {
    let from = parse_modules(from);
    let to = parse_modules(to);
    if from.is_empty() != to.is_empty() {
        eprintln!(
            "[Warn] Module graph parse asymmetry detected. Falling back to per-target hash diff. See https://github.com/Tinder/bazel-diff/issues/335"
        );
        return BTreeSet::new();
    }
    from.keys()
        .chain(to.keys())
        .filter_map(|key| match (from.get(key), to.get(key)) {
            (Some(left), Some(right)) if left.version == right.version => None,
            (_, Some(module)) | (Some(module), None) => Some(module.name.clone()),
            (None, None) => None,
        })
        .collect()
}

fn canonical_is_base_for_module(canonical: &str, module: &str) -> bool {
    let Some(rest) = canonical.strip_prefix(module) else {
        return false;
    };
    let Some(separator) = rest.chars().next() else {
        return false;
    };
    if separator != '+' && separator != '~' {
        return false;
    }
    let version = &rest[separator.len_utf8()..];
    !version.contains('+') && !version.contains('~')
}

/// Whether the end revision's workspace resolves its dependencies through Bzlmod, which decides
/// the default of `--excludeExternalTargets` for impacted targets.
///
/// A hash file carries the module graph only when `bazel mod graph` answered while it was
/// generated, which is exactly when [`BazelOptions::is_bzlmod_enabled`] would have answered yes
/// for that revision. Reading it there spares the probe's Bazel invocation, which on a cold
/// server (a CI job that downloads hashes generated elsewhere) means starting Bazel and
/// resolving the module graph just to learn a boolean. Without a module graph the hash file
/// cannot tell Bzlmod off from a graph that was never recorded, so Bazel is asked as before.
pub fn bzlmod_enabled_for(to: &HashFileData, bazel: &BazelOptions) -> bool {
    records_bzlmod(to) || bazel.is_bzlmod_enabled()
}

fn records_bzlmod(hashes: &HashFileData) -> bool {
    hashes
        .module_graph_json
        .as_deref()
        .is_some_and(|graph| !graph.trim().is_empty())
}

pub fn impacted_with_module_changes(
    from: &HashFileData,
    to: &HashFileData,
    bazel: Option<&BazelOptions>,
) -> Result<BTreeSet<String>> {
    impacted_with_module_query(from, to, bazel.is_some(), |expression| {
        bazel.unwrap().query(expression, false)
    })
}

/// Replay the module overlay on the two complete, unconfigured graphs produced during
/// hashing. This is a shadow path: callers must bind the edges to the exact hash captures
/// and compare downstream selections before letting it drive CI. It never opens Bazel.
pub fn shadow_impacted_with_module_edges(
    from: &HashFileData,
    to: &HashFileData,
    from_edges: &BTreeMap<String, Vec<String>>,
    to_edges: &BTreeMap<String, Vec<String>>,
) -> Result<BTreeSet<String>> {
    fn module_graph(file: &HashFileData) -> Result<&str> {
        anyhow::ensure!(
            file.configured_roots.is_none() && file.partial.is_none(),
            "module shadow requires full unconfigured hash captures"
        );
        let graph = file.module_graph_json.as_deref().unwrap_or_default();
        anyhow::ensure!(
            usable_module_graph(graph),
            "module shadow needs a usable Bzlmod graph"
        );
        Ok(graph)
    }
    let changed = changed_modules(module_graph(from)?, module_graph(to)?);
    let mut impacted = impacted_targets(&from.hashes, &to.hashes, None, true)?
        .into_iter()
        .filter(|label| workspace_label(label))
        .collect::<BTreeSet<_>>();
    for (file, edges) in [(from, from_edges), (to, to_edges)] {
        anyhow::ensure!(
            file.hashes.keys().eq(edges.keys()),
            "module shadow edge roster does not match hash roster"
        );
        let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut visited = HashSet::new();
        let mut pending = Vec::new();
        for (label, deps) in edges {
            for dep in deps {
                anyhow::ensure!(
                    file.hashes.contains_key(dep),
                    "module shadow edge has no endpoint: {dep}"
                );
                reverse.entry(dep).or_default().push(label);
            }
            let repo = label
                .strip_prefix("@@")
                .and_then(|label| label.split_once("//"))
                .map(|(repo, _)| repo);
            if repo.is_some_and(|repo| {
                changed
                    .iter()
                    .any(|m| canonical_is_base_for_module(repo, m))
            }) {
                visited.insert(label.as_str());
                pending.push(label.as_str());
            }
        }
        // Traverse the two graphs independently. Unioning their edges would create paths
        // that never existed at either revision; baseline traversal still catches removals.
        while let Some(label) = pending.pop() {
            if workspace_label(label) && to.hashes.contains_key(label) {
                impacted.insert(label.to_owned());
            }
            if let Some(dependents) = reverse.get(label) {
                pending.extend(
                    dependents
                        .iter()
                        .copied()
                        .filter(|dep| visited.insert(*dep)),
                );
            }
        }
    }
    Ok(impacted)
}

fn workspace_label(label: &str) -> bool {
    main_label(label).is_some_and(|label| !label.starts_with("//external:"))
}

/// Compare one standalone hash pair and retain the native paths and MODULE obligations.
pub fn impact_graph(
    from: &HashFileData,
    to: &HashFileData,
    dep_edges: &BTreeMap<String, Vec<String>>,
    bazel: Option<&BazelOptions>,
    target_types: Option<&HashSet<String>>,
    exclude_external: bool,
) -> Result<crate::model::ImpactGraph> {
    let mut forced = BTreeSet::new();
    visit_module_overlay(
        from,
        to,
        bazel.is_some(),
        |expression| bazel.unwrap().query(expression, false),
        |label| {
            forced.insert(label);
        },
    );
    crate::model::hash_file_impact_graph(
        from,
        to,
        dep_edges,
        &forced,
        target_types,
        exclude_external,
    )
}

fn main_label(label: &str) -> Option<&str> {
    let label = crate::bazel::main_repo_label_key(label);
    label.starts_with("//").then_some(label)
}

fn impacted_with_module_query(
    from: &HashFileData,
    to: &HashFileData,
    can_query: bool,
    query: impl FnMut(&str) -> Result<Vec<Target>>,
) -> Result<BTreeSet<String>> {
    let mut impacted = impacted_targets(&from.hashes, &to.hashes, None, false)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    visit_module_overlay(from, to, can_query, query, |label| {
        impacted.insert(label);
    });
    Ok(impacted)
}

fn visit_module_overlay(
    from: &HashFileData,
    to: &HashFileData,
    can_query: bool,
    mut query: impl FnMut(&str) -> Result<Vec<Target>>,
    mut emit: impl FnMut(String),
) {
    fn repo_inventory(file: &HashFileData) -> &BTreeMap<String, crate::model::TargetHash> {
        file.configured_roots
            .as_ref()
            .map_or(&file.hashes, |view| &view.hashes)
    }
    if from.module_graph_json == to.module_graph_json {
        return;
    }
    let (Some(from_graph), Some(to_graph)) = (
        from.module_graph_json.as_deref(),
        to.module_graph_json.as_deref(),
    ) else {
        return;
    };
    let changed = changed_modules(from_graph, to_graph);
    if changed.is_empty() {
        return;
    }
    if !can_query {
        for label in to.hashes.keys() {
            emit(label.clone());
        }
        return;
    }
    let canonical_repos = repo_inventory(from)
        .keys()
        .chain(repo_inventory(to).keys())
        .filter_map(|label| {
            label
                .strip_prefix("@@")
                .and_then(|label| label.split_once("//"))
                .map(|(repo, _)| repo)
        })
        .collect::<HashSet<_>>();
    let repos = canonical_repos
        .into_iter()
        .filter(|repo| {
            changed
                .iter()
                .any(|module| canonical_is_base_for_module(repo, module))
        })
        .collect::<BTreeSet<_>>();
    if repos.is_empty() {
        return;
    }
    let expression = format!(
        "rdeps(//..., {})",
        repos
            .iter()
            .map(|repo| format!("@@{repo}//..."))
            .collect::<Vec<_>>()
            .join(" + ")
    );
    match query(&expression) {
        Ok(targets) if to.configured_roots.is_some() => {
            let dependency_roots: HashSet<_> = targets
                .iter()
                .filter_map(target_name)
                .filter_map(main_label)
                .collect();
            for label in to.hashes.keys().filter(|label| {
                main_label(label).is_some_and(|label| dependency_roots.contains(label))
            }) {
                emit(label.clone());
            }
        }
        Ok(targets) => {
            for label in targets
                .iter()
                .filter_map(target_name)
                .filter(|label| !label.starts_with("@@"))
            {
                emit(label.to_owned());
            }
        }
        Err(error) => {
            eprintln!(
                "[Warn] Unioned rdeps query failed ({error}); conservatively including workspace targets"
            );
            let workspace_targets = to
                .hashes
                .keys()
                .filter(|label| {
                    if to.configured_roots.is_some() {
                        main_label(label).is_some_and(|label| !label.starts_with("//external:"))
                    } else {
                        !label.starts_with("@@") && !label.starts_with("//external:")
                    }
                })
                .cloned()
                .collect::<Vec<_>>();
            if workspace_targets.is_empty() {
                for label in to.hashes.keys() {
                    emit(label.clone());
                }
            } else {
                for label in workspace_targets {
                    emit(label);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TargetHash;
    use crate::proto::blaze_query::{target, Rule, Target};

    fn hash(kind: &str, value: &str) -> TargetHash {
        TargetHash {
            kind: kind.to_owned(),
            hash: value.into(),
            direct_hash: value.into(),
        }
    }

    fn graph(version: &str) -> String {
        format!(
            r#"noise before JSON
            {{
              "key": "<root>",
              "name": "root",
              "version": "",
              "apparentName": "root",
              "dependencies": [
                {{
                  "key": "rules_go@{version}",
                  "name": "rules_go",
                  "version": "{version}",
                  "apparentName": "rules_go",
                  "dependencies": [
                    {{
                      "key": "gazelle@0.40.0",
                      "name": "gazelle",
                      "version": "0.40.0",
                      "apparentName": "gazelle"
                    }}
                  ]
                }}
              ]
            }}"#
        )
    }

    fn root_only_graph() -> &'static str {
        r#"{
          "key": "<root>",
          "name": "root",
          "version": "",
          "apparentName": "root",
          "dependencies": []
        }"#
    }

    fn rule_target(name: &str) -> Target {
        let mut target = Target::default();
        target.r#type = target::Discriminator::Rule;
        target.rule = buffa::MessageField::some(Rule {
            name: name.to_owned(),
            rule_class: "sh_library".to_owned(),
            ..Default::default()
        });
        target
    }

    #[test]
    fn canonical_base_excludes_extension_repos() {
        assert!(canonical_is_base_for_module("rules_go+0.50.1", "rules_go"));
        assert!(canonical_is_base_for_module("rules_go~0.50.1", "rules_go"));
        assert!(!canonical_is_base_for_module(
            "rules_go++extensions+toolchains",
            "rules_go"
        ));
        assert!(!canonical_is_base_for_module("rules_go", "rules_go"));
        assert!(!canonical_is_base_for_module("rules_go_0.50.1", "rules_go"));
        assert!(!canonical_is_base_for_module("gazelle+0.40.0", "rules_go"));
    }

    #[test]
    fn parses_nested_modules_and_ignores_invalid_nodes() {
        let modules = parse_modules(&graph("0.50.1"));
        assert_eq!(modules["rules_go@0.50.1"].name, "rules_go");
        assert_eq!(modules["rules_go@0.50.1"].version, "0.50.1");
        assert_eq!(modules["gazelle@0.40.0"].name, "gazelle");
        assert_eq!(modules["<root>"].name, "root");
        assert!(parse_modules("not json").is_empty());
        assert!(parse_modules(r#"{"dependencies":[1, null, []]}"#).is_empty());
    }

    #[test]
    fn detects_added_removed_and_upgraded_modules() {
        assert_eq!(
            changed_modules(&graph("0.49.0"), &graph("0.50.1")),
            BTreeSet::from(["rules_go".to_owned()])
        );
        assert_eq!(
            changed_modules(root_only_graph(), &graph("0.50.1")),
            BTreeSet::from(["gazelle".to_owned(), "rules_go".to_owned()])
        );
        assert_eq!(
            changed_modules(&graph("0.50.1"), root_only_graph()),
            BTreeSet::from(["gazelle".to_owned(), "rules_go".to_owned()])
        );
        assert!(changed_modules(&graph("0.50.1"), &graph("0.50.1")).is_empty());
        assert!(changed_modules("invalid", &graph("0.50.1")).is_empty());
    }

    #[test]
    fn offline_shadow_uses_both_snapshots_and_fails_closed() {
        let snapshot = |version: &str, names: &[&str]| HashFileData {
            module_graph_json: Some(
                serde_json::json!({
                    "key": "<root>", "name": "root", "version": "", "apparentName": "root",
                    "root": true, "indirectDependencies": [], "cycles": [],
                    "dependencies": [{"key": format!("dep@{version}"), "name": "dep",
                        "version": version, "apparentName": "dep", "dependencies": []}]
                })
                .to_string(),
            ),
            hashes: names
                .iter()
                .map(|target| (target.to_string(), hash("Rule", "same")))
                .collect(),
            ..Default::default()
        };
        let locator = "@@dep+//:input";
        let before = snapshot(
            "1.0.0",
            &[
                locator,
                "//:old_reader",
                "//:new_reader",
                "//:unrelated",
                "//:removed",
            ],
        );
        let after = snapshot(
            "2.0.0",
            &[locator, "//:old_reader", "//:new_reader", "//:unrelated"],
        );
        let mut old: BTreeMap<String, Vec<String>> =
            before.hashes.keys().map(|k| (k.clone(), vec![])).collect();
        let mut new: BTreeMap<String, Vec<String>> =
            after.hashes.keys().map(|k| (k.clone(), vec![])).collect();
        old.insert("//:old_reader".into(), vec![locator.into()]);
        old.insert("//:removed".into(), vec![locator.into()]);
        new.insert("//:new_reader".into(), vec![locator.into()]);
        let impacted = shadow_impacted_with_module_edges(&before, &after, &old, &new).unwrap();
        assert_eq!(
            impacted,
            BTreeSet::from(["//:old_reader".into(), "//:new_reader".into()])
        );

        new.remove("//:new_reader");
        let err = shadow_impacted_with_module_edges(&before, &after, &old, &new).unwrap_err();
        assert!(err.to_string().contains("edge roster"));
        new.insert("//:new_reader".into(), vec!["//:absent".into()]);
        let err = shadow_impacted_with_module_edges(&before, &after, &old, &new).unwrap_err();
        assert!(err.to_string().contains("no endpoint"));
    }

    #[test]
    fn records_bzlmod_only_for_a_recorded_module_graph() {
        let with_graph = |graph: Option<&str>| HashFileData {
            module_graph_json: graph.map(str::to_owned),
            ..Default::default()
        };
        assert!(records_bzlmod(&with_graph(Some(&graph("0.50.1")))));
        // No graph, or an empty answer, leaves the question to Bazel.
        assert!(!records_bzlmod(&with_graph(None)));
        assert!(!records_bzlmod(&with_graph(Some(""))));
        assert!(!records_bzlmod(&with_graph(Some(" \n"))));
    }

    #[test]
    fn verified_module_snapshot_requires_usable_data() {
        let mut graph = serde_json::json!({
            "key": "<root>",
            "name": "root",
            "version": "",
            "apparentName": "root",
            "dependencies": [],
            "indirectDependencies": [],
            "cycles": [],
            "root": true,
        });
        assert!(usable_module_graph(&graph.to_string()));
        for invalid in ["", "{", r#"{"key":"<root>"}"#] {
            assert!(!usable_module_graph(invalid));
        }
        graph["dependencies"] = serde_json::json!([
            {
                "key": "ext@_", "name": "ext", "version": "", "apparentName": "ext",
                "dependencies": [], "indirectDependencies": [], "cycles": []
            },
            {
                "key": "tool@_", "name": "tool", "version": "", "apparentName": "tool",
                "dependencies": [{
                    "key": "ext@_", "name": "ext", "version": "", "apparentName": "ext",
                    "unexpanded": true
                }],
                "indirectDependencies": [], "cycles": []
            }
        ]);
        assert!(usable_module_graph(&graph.to_string()));
        graph["dependencies"] = Value::Null;
        assert!(!usable_module_graph(&graph.to_string()));
    }

    #[test]
    fn module_changes_cover_conservative_and_noop_paths() {
        let unchanged = BTreeMap::from([("//app:lib".to_owned(), hash("Rule", "same"))]);
        let changed = BTreeMap::from([
            ("//app:lib".to_owned(), hash("Rule", "new")),
            (
                "@@rules_go+0.50.1//go:def.bzl".to_owned(),
                hash("SourceFile", "external"),
            ),
        ]);
        let base = HashFileData {
            hashes: unchanged.clone(),
            module_graph_json: Some(graph("0.49.0")),
            ..Default::default()
        };

        let same_graph = HashFileData {
            hashes: changed.clone(),
            module_graph_json: base.module_graph_json.clone(),
            ..Default::default()
        };
        assert_eq!(
            impacted_with_module_changes(&base, &same_graph, None).unwrap(),
            BTreeSet::from([
                "//app:lib".to_owned(),
                "@@rules_go+0.50.1//go:def.bzl".to_owned()
            ])
        );

        let missing_graph = HashFileData {
            hashes: changed.clone(),
            module_graph_json: None,
            ..Default::default()
        };
        assert_eq!(
            impacted_with_module_changes(&base, &missing_graph, None).unwrap(),
            BTreeSet::from([
                "//app:lib".to_owned(),
                "@@rules_go+0.50.1//go:def.bzl".to_owned()
            ])
        );

        let upgraded = HashFileData {
            hashes: changed.clone(),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        assert_eq!(
            impacted_with_module_changes(&base, &upgraded, None).unwrap(),
            changed.keys().cloned().collect()
        );

        let extension_only = HashFileData {
            hashes: BTreeMap::from([(
                "@@rules_go++extensions+toolchain//:repo".to_owned(),
                hash("Rule", "changed"),
            )]),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        assert_eq!(
            impacted_with_module_changes(&base, &extension_only, None).unwrap(),
            BTreeSet::from(["@@rules_go++extensions+toolchain//:repo".to_owned()])
        );
    }

    #[test]
    fn module_query_unions_workspace_dependents() {
        let from = HashFileData {
            hashes: BTreeMap::from([
                (
                    "@@rules_go+0.49.0//go:def.bzl".into(),
                    hash("SourceFile", "old"),
                ),
                ("//app:unchanged".into(), hash("Rule", "same")),
            ]),
            module_graph_json: Some(graph("0.49.0")),
            ..Default::default()
        };
        let to = HashFileData {
            hashes: BTreeMap::from([
                (
                    "@@rules_go+0.50.1//go:def.bzl".into(),
                    hash("SourceFile", "new"),
                ),
                ("//app:unchanged".into(), hash("Rule", "same")),
            ]),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        let mut expression = String::new();
        let impacted = impacted_with_module_query(&from, &to, true, |query| {
            expression = query.to_owned();
            Ok(vec![rule_target("//app:one"), rule_target("//app:two")])
        })
        .unwrap();
        assert_eq!(
            expression,
            "rdeps(//..., @@rules_go+0.49.0//... + @@rules_go+0.50.1//...)"
        );
        assert!(impacted.contains("//app:one"));
        assert!(impacted.contains("//app:two"));
        assert!(!impacted.contains("//app:unchanged"));
    }

    #[test]
    fn removed_module_resolves_from_starting_hashes() {
        let from = HashFileData {
            hashes: BTreeMap::from([(
                "@@rules_go+0.49.0//go:def.bzl".into(),
                hash("SourceFile", "old"),
            )]),
            module_graph_json: Some(graph("0.49.0")),
            ..Default::default()
        };
        let to = HashFileData {
            hashes: BTreeMap::from([("//app:consumer".into(), hash("Rule", "same"))]),
            module_graph_json: Some(root_only_graph().to_owned()),
            ..Default::default()
        };
        assert!(impacted_with_module_query(&from, &to, true, |_| {
            Ok(vec![rule_target("//app:consumer")])
        })
        .unwrap()
        .contains("//app:consumer"));
    }

    #[test]
    fn module_query_failure_uses_workspace_or_all_hashes() {
        let from = HashFileData {
            hashes: BTreeMap::from([(
                "@@rules_go+0.49.0//go:def.bzl".into(),
                hash("SourceFile", "old"),
            )]),
            module_graph_json: Some(graph("0.49.0")),
            ..Default::default()
        };
        let mixed = HashFileData {
            hashes: BTreeMap::from([
                ("//app:app".into(), hash("Rule", "same")),
                (
                    "@@rules_go+0.50.1//go:def.bzl".into(),
                    hash("SourceFile", "new"),
                ),
                ("//external:rules_go".into(), hash("Rule", "bridge")),
            ]),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        assert_eq!(
            impacted_with_module_query(&from, &mixed, true, |_| {
                Err(anyhow::anyhow!("query failed"))
            })
            .unwrap(),
            BTreeSet::from([
                "//app:app".to_owned(),
                "@@rules_go+0.50.1//go:def.bzl".to_owned(),
                "//external:rules_go".to_owned()
            ])
        );

        let bzlmod_only = HashFileData {
            hashes: BTreeMap::from([
                (
                    "@@rules_go+0.50.1//go:def.bzl".into(),
                    hash("SourceFile", "new"),
                ),
                (
                    "@@rules_go+0.50.1//go:toolchain".into(),
                    hash("Rule", "toolchain"),
                ),
                ("//external:rules_go".into(), hash("Rule", "bridge")),
            ]),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        assert_eq!(
            impacted_with_module_query(&from, &bzlmod_only, true, |_| {
                Err(anyhow::anyhow!("query failed"))
            })
            .unwrap(),
            bzlmod_only.hashes.keys().cloned().collect()
        );
    }

    #[test]
    fn changed_module_does_not_match_extension_or_substring_repositories() {
        let from = HashFileData {
            hashes: BTreeMap::from([(
                "@@aspect_bazel_lib+1.0.0//:base".into(),
                hash("Rule", "old"),
            )]),
            module_graph_json: Some(
                graph("1.0.0")
                    .replace("rules_go", "aspect_bazel_lib")
                    .replace("gazelle", "unrelated"),
            ),
            ..Default::default()
        };
        let to = HashFileData {
            hashes: BTreeMap::from([
                (
                    "@@aspect_bazel_lib++toolchains+bats//:repo".into(),
                    hash("Rule", "same"),
                ),
                (
                    "@@my_aspect_bazel_lib_wrapper+2.0//:repo".into(),
                    hash("Rule", "same"),
                ),
            ]),
            module_graph_json: Some(
                graph("2.0.0")
                    .replace("rules_go", "aspect_bazel_lib")
                    .replace("gazelle", "unrelated"),
            ),
            ..Default::default()
        };
        assert_eq!(
            impacted_with_module_changes(&from, &to, None).unwrap(),
            to.hashes.keys().cloned().collect()
        );
    }

    /// The module graph is compared by parsed modules, not by text: two `bazel mod graph`
    /// outputs that differ only in formatting or in Bazel's chatter before the JSON name the
    /// same modules at the same versions, so the result is the plain hash diff and Bazel is
    /// never asked anything.
    #[test]
    fn equivalent_module_graph_text_is_not_a_module_change() {
        let from = HashFileData {
            hashes: BTreeMap::from([
                ("//app:lib".into(), hash("Rule", "old")),
                ("//app:untouched".into(), hash("Rule", "same")),
            ]),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        let reformatted = graph("0.50.1")
            .replace("noise before JSON", "INFO: Invocation ID: 1234")
            .replace('\n', "")
            .replace("  ", " ");
        assert_ne!(reformatted, graph("0.50.1"));
        let to = HashFileData {
            hashes: BTreeMap::from([
                ("//app:lib".into(), hash("Rule", "new")),
                ("//app:untouched".into(), hash("Rule", "same")),
            ]),
            module_graph_json: Some(reformatted),
            ..Default::default()
        };
        let impacted = impacted_with_module_query(&from, &to, true, |expression| {
            panic!("unexpected Bazel query {expression}")
        })
        .unwrap();
        assert_eq!(impacted, BTreeSet::from(["//app:lib".to_owned()]));
    }

    /// A changed module whose repository no hash file mentions (nothing in either revision was
    /// hashed under `@@module+version//`) has no repository to query dependents of, so the
    /// result is the plain hash diff and Bazel is never asked anything.
    #[test]
    fn changed_module_without_hashed_repositories_skips_the_query() {
        let from = HashFileData {
            hashes: BTreeMap::from([
                ("//app:lib".into(), hash("Rule", "old")),
                ("@@gazelle+0.40.0//:gazelle".into(), hash("Rule", "same")),
            ]),
            module_graph_json: Some(graph("0.49.0")),
            ..Default::default()
        };
        let to = HashFileData {
            hashes: BTreeMap::from([
                ("//app:lib".into(), hash("Rule", "new")),
                ("@@gazelle+0.40.0//:gazelle".into(), hash("Rule", "same")),
            ]),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        assert_eq!(
            changed_modules(&graph("0.49.0"), &graph("0.50.1")),
            BTreeSet::from(["rules_go".to_owned()])
        );
        let impacted = impacted_with_module_query(&from, &to, true, |expression| {
            panic!("unexpected Bazel query {expression}")
        })
        .unwrap();
        assert_eq!(impacted, BTreeSet::from(["//app:lib".to_owned()]));
    }

    /// The rdeps query is scoped to `//...`, but Bazel can still answer with targets of the
    /// external repositories themselves; only workspace targets are added to the result, and
    /// targets that are not rules or files contribute nothing.
    #[test]
    fn module_query_results_keep_workspace_targets_only() {
        let from = HashFileData {
            hashes: BTreeMap::from([(
                "@@rules_go+0.49.0//go:def.bzl".into(),
                hash("SourceFile", "old"),
            )]),
            module_graph_json: Some(graph("0.49.0")),
            ..Default::default()
        };
        let to = HashFileData {
            hashes: BTreeMap::from([(
                "@@rules_go+0.50.1//go:def.bzl".into(),
                hash("SourceFile", "new"),
            )]),
            module_graph_json: Some(graph("0.50.1")),
            ..Default::default()
        };
        let impacted = impacted_with_module_query(&from, &to, true, |_| {
            Ok(vec![
                rule_target("//app:consumer"),
                rule_target("@@rules_go+0.50.1//go:tool"),
                Target::default(),
            ])
        })
        .unwrap();
        assert_eq!(
            impacted,
            BTreeSet::from([
                "//app:consumer".to_owned(),
                "@@rules_go+0.50.1//go:def.bzl".to_owned(),
            ])
        );
    }
}
