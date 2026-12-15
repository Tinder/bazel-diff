use crate::bazel::{
    encode_configured_input, encoded_rule_attributes, split_configured, target_label, target_name,
    AliasSource, BazelOptions, EncodedAttribute, EncodedTargets, FilegroupWitness, QueriedTargets,
    RepositoryInputGroup, RepositoryInputs, ScopedSources, VerifiedQuery,
};
use crate::cancel::{self, Cancellation};
use crate::components::{component_digest, member_digest, Completion, Components, Visit};
use crate::model::{ConfiguredRoots, HashFileData, TargetHash, REPOSITORY_DEFINITION_KIND};
use crate::partial::{self, RecipeRecorder, RuleRecipe, TreeIndex};
use crate::proto::blaze_query::{attribute::Discriminator as AttributeKind, target, Rule, Target};
use anyhow::{anyhow, bail, Context, Result};
use buffa::{EncodeSink, Message, SizeCache};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{
    btree_map::Entry as BTreeEntry, hash_map::Entry, BTreeMap, BTreeSet, HashMap, HashSet,
};
use std::fs::{self, File};
use std::io::Read;
use std::num::NonZeroUsize;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

type DigestBytes = [u8; 32];
const DEFAULT_HASH_THREADS: usize = 4;
const FILE_HASH_BUFFER_SIZE: usize = 64 * 1024;

pub(crate) fn hash_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::env::var("RAYON_NUM_THREADS")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|threads| *threads > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .min(DEFAULT_HASH_THREADS)
            });
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("bazel-diff-hash-{index}"))
            .build()
            .expect("build hashing thread pool")
    })
}

#[derive(Clone, Debug)]
pub struct HashOptions {
    pub bazel: BazelOptions,
    pub content_hashes: Option<BTreeMap<String, String>>,
    pub ignored_attributes: HashSet<String>,
    pub seed_filepaths: BTreeSet<PathBuf>,
    pub modified_filepaths: BTreeSet<PathBuf>,
    pub track_deps: bool,
    pub always_affected_tags: HashSet<String>,
    /// Partial-graph mode (`--partialGraph`): the hashed revision's `git ls-tree`. When
    /// set, main-repository sources are digested from the tree instead of the working tree, every
    /// rule's hashing recipe is recorded, and the hashes are computed by evaluating those recipes
    /// (see [`crate::partial`]), so that an entry derived from this one later is identical to
    /// what a full generation would produce.
    pub partial_tree: Option<Arc<TreeIndex>>,
}

#[derive(Clone, Debug)]
struct TargetDigest {
    overall: DigestBytes,
    direct: DigestBytes,
    // The traversal cache and the output share these labels until all parents have been hashed.
    deps: Option<Rc<Vec<String>>>,
}

struct TargetDigestBuilder {
    overall: Sha256,
    direct: Sha256,
    deps: Vec<String>,
    track_deps: bool,
    // Keep verification storage out of every cached normal target digest.
    verification: Option<Box<Sha256>>,
    /// Partial-graph mode: the recipe under construction. Every direct contribution that is not
    /// a source digest also feeds `static`; source inputs and dependency keys are listed in
    /// contribution order.
    recipe: Option<RecipeBuilder>,
}

struct RecipeBuilder {
    fixed: Sha256,
    sources: Vec<String>,
    deps: Vec<String>,
}

impl TargetDigestBuilder {
    fn new(track_deps: bool, record_recipe: bool) -> Self {
        Self {
            overall: Sha256::new(),
            direct: Sha256::new(),
            deps: Vec::new(),
            track_deps,
            verification: None,
            recipe: record_recipe.then(|| RecipeBuilder {
                fixed: Sha256::new(),
                sources: Vec::new(),
                deps: Vec::new(),
            }),
        }
    }

    /// A direct contribution that is not a source digest.
    fn direct(&mut self, bytes: impl AsRef<[u8]>) {
        self.direct.update(&bytes);
        if let Some(recipe) = &mut self.recipe {
            recipe.fixed.update(bytes);
        }
    }

    /// The digest of a source input.
    fn source(&mut self, label: &str, digest: impl AsRef<[u8]>) {
        self.direct.update(digest);
        if let Some(recipe) = &mut self.recipe {
            recipe.sources.push(label.to_owned());
        }
    }

    /// The overall digest of a dependency: `label` is the key the edge names (for
    /// `--trackDeps`), `canonical` the rule that was hashed (for the recipe).
    fn transitive(
        &mut self,
        label: &str,
        canonical: impl FnOnce() -> String,
        bytes: impl AsRef<[u8]>,
    ) {
        self.overall.update(bytes);
        self.dependency(label, canonical);
    }

    /// Records an edge and its recipe input independently of its digest.
    fn dependency(&mut self, label: &str, canonical: impl FnOnce() -> String) {
        if self.track_deps {
            self.deps.push(label.to_owned());
        }
        if let Some(recipe) = &mut self.recipe {
            recipe.deps.push(canonical());
        }
    }

    fn start_verification(&mut self, context: DigestBytes) {
        let mut verification = Sha256::new();
        verification.update(b"verified configured context\0");
        verification.update(context);
        self.verification = Some(Box::new(verification));
    }

    fn verification_input(&mut self, label: &str, context: Option<DigestBytes>) {
        match (&mut self.verification, context) {
            (Some(verification), Some(context)) => {
                verification.update((label.len() as u64).to_le_bytes());
                verification.update(label.as_bytes());
                verification.update(context);
            }
            _ => self.verification = None,
        }
    }

    fn finish_verification(&mut self) -> Option<DigestBytes> {
        self.verification
            .take()
            .map(|digest| (*digest).finalize().into())
    }

    fn finish(mut self) -> (TargetDigest, Option<RuleRecipe>) {
        let direct = self.direct.finalize().into();
        self.overall.update(direct);
        let recipe = self.recipe.map(|recipe| {
            RuleRecipe::new(recipe.fixed.finalize().into(), recipe.sources, recipe.deps)
        });
        (
            TargetDigest {
                overall: self.overall.finalize().into(),
                direct,
                deps: (!self.deps.is_empty()).then(|| Rc::new(self.deps)),
            },
            recipe,
        )
    }
}

enum HashTarget {
    Rule(String),
    RepositoryDefinition(String),
    Generated {
        name: String,
        generating_rule: String,
    },
    Source(String),
}

impl HashTarget {
    fn label(&self) -> &str {
        match self {
            HashTarget::Rule(label)
            | HashTarget::RepositoryDefinition(label)
            | HashTarget::Source(label) => label,
            HashTarget::Generated {
                name,
                generating_rule: _,
            } => name,
        }
    }
}

struct SourceTarget {
    name: String,
    subincludes: Vec<String>,
}

/// Wall-clock breakdown of one hash generation, in pipeline order: the `bazel query` for all
/// targets (including proto parsing), obtaining the module graph for metadata, and seeding plus
/// hashing every source file and target.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GenerationTimings {
    pub bazel_query_millis: u64,
    pub module_graph_millis: u64,
    pub target_hash_millis: u64,
}

/// Milliseconds since `started`, saturating rather than truncating past `u64::MAX` (about 584
/// million years).
pub(crate) fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub fn generate_hashes(options: &HashOptions) -> Result<HashFileData> {
    generate_hashes_timed(options).map(|(data, _)| data)
}

pub fn generate_hashes_timed(options: &HashOptions) -> Result<(HashFileData, GenerationTimings)> {
    generate_hashes_timed_inner(options, false, false)
}

/// Retains supplemental loading-phase facts while generating a fresh ordinary graph.
pub fn generate_hashes_with_toolchain_inputs(options: &HashOptions) -> Result<HashFileData> {
    if options.bazel.use_cquery || options.partial_tree.is_some() {
        anyhow::bail!("--includeToolchainInputs requires fresh ordinary generation");
    }
    generate_hashes_timed_inner(options, false, true).map(|(file, _)| file)
}

/// Captures a fresh configured graph to verify normal input coverage and retain the additional
/// context needed for a stable comparison. Historical, partial, or caller-overridden source
/// hashes cannot establish this coverage.
pub fn generate_verified_hashes(options: &HashOptions) -> Result<HashFileData> {
    if options.content_hashes.is_some()
        || !options.modified_filepaths.is_empty()
        || options.partial_tree.is_some()
        || !options.ignored_attributes.is_empty()
        || options.bazel.exclude_targets_query.is_some()
        || options.bazel.exclude_external_targets
    {
        bail!(
            "--verifyConfiguredRoots requires full physical hashes without ignored attributes or excluded targets"
        );
    }
    generate_hashes_timed_inner(options, true, false).map(|(data, _)| data)
}

fn generate_hashes_timed_inner(
    options: &HashOptions,
    verify: bool,
    include_toolchain_inputs: bool,
) -> Result<(HashFileData, GenerationTimings)> {
    if options.bazel.isolated_dependency_root.is_some()
        && (options.content_hashes.is_some()
            || !options.modified_filepaths.is_empty()
            || options.partial_tree.is_some())
    {
        anyhow::bail!("--isolatedDependencyRoot requires full physical source hashing");
    }
    let mut definition_digests = PreparedRules::default();
    let mut digests = Vec::new();
    let query_started = Instant::now();
    let mut prepare = |batch: &mut [Target],
                       encoded: &EncodedTargets<'_>,
                       inputs,
                       ordinary_inputs: Option<Vec<String>>| {
        let prehash = |target: &mut Target,
                       encoded: &[EncodedAttribute<'_>],
                       repository_inputs,
                       ordinary_inputs| {
            let rule = target.rule.as_option_mut()?;
            // Read before `prehash_rule` drops the attributes they come from.
            let loading_inputs = partial_loading_inputs(options, rule);
            Some((
                rule.name.clone(),
                PreparedRule {
                    definition_digest: prehash_encoded_rule(
                        rule,
                        encoded,
                        &options.ignored_attributes,
                    ),
                    repository_inputs,
                    loading_inputs,
                },
                ordinary_inputs,
            ))
        };
        // Attributes the decoder left encoded, read back per target into a reused buffer.
        let encoded_for = |index: usize| encoded.get(index).copied().unwrap_or_default();
        if let [target] = batch {
            let mut attributes = Vec::new();
            encoded_rule_attributes(encoded_for(0), &mut attributes);
            definition_digests.extend(prehash(target, &attributes, inputs, ordinary_inputs));
        } else {
            // Keep query order for duplicate names, even when the hashes complete out of order.
            batch
                .par_iter_mut()
                .enumerate()
                .map_init(Vec::new, |attributes, (index, target)| {
                    attributes.clear();
                    encoded_rule_attributes(encoded_for(index), attributes);
                    prehash(target, attributes, inputs.clone(), ordinary_inputs.clone())
                })
                .collect_into_vec(&mut digests);
            definition_digests.extend(digests.drain(..).flatten());
        }
    };
    let queried = if verify {
        options
            .bazel
            .query_all_targets_verified_with(|batch, inputs| prepare(batch, &[], inputs, None))?
    } else {
        // A partial-graph tree is the workspace itself, and its recipes keep the observed
        // toolchain edges: every change that can alter them forces a full generation.
        options.bazel.query_all_targets_encoded(
            true,
            options.partial_tree.is_some()
                || (options.content_hashes.is_none() && options.modified_filepaths.is_empty()),
            &mut prepare,
        )?
    };
    for (kind, fingerprints) in [
        ("toolchain registration order", &queried.registration_hashes),
        (
            "toolchain supplier repository inputs",
            &queried.supplier_hashes,
        ),
    ] {
        for (name, fingerprint) in fingerprints {
            if let Some(prepared) = definition_digests
                .ids
                .get(name)
                .and_then(|&id| definition_digests.prepared[id].as_mut())
            {
                let mut hash = Sha256::new();
                hash.update(prepared.definition_digest);
                hash.update(kind);
                hash.update(fingerprint);
                prepared.definition_digest = hash.finalize().into();
            }
        }
    }
    let observations = if include_toolchain_inputs {
        match options.bazel.observed_toolchains(
            &queried.targets,
            queried.root_mapping.as_deref(),
            options.track_deps,
        ) {
            Ok(index) => Some(index),
            Err(error) => {
                options.bazel.check_cancelled()?;
                eprintln!("[Warn] toolchain declaration observation unavailable: {error:#}");
                Some(crate::toolchain_candidates::ObservedToolchains {
                    version: 1,
                    unresolved: BTreeSet::from(["declaration observation unavailable".into()]),
                    ..Default::default()
                })
            }
        }
    } else {
        None
    };
    let bazel_query_millis = elapsed_millis(query_started);
    // The query is the phase worth cancelling; a request abandoned during it stops here instead
    // of hashing targets nobody will read.
    options.bazel.check_cancelled()?;
    let (mut data, mut timings) = hash_targets_with_digests(options, queried, definition_digests)?;
    data.observed_toolchains = observations;
    timings.bazel_query_millis = bazel_query_millis;
    Ok((data, timings))
}

pub fn hash_targets(options: &HashOptions, targets: Vec<Target>) -> Result<HashFileData> {
    options.bazel.check_raw_targets_supported()?;
    hash_targets_with_digests(
        options,
        QueriedTargets {
            registration_hashes: BTreeMap::new(),
            supplier_hashes: BTreeMap::new(),
            targets,
            verification: None,
            configured_roots: None,
            module_graph_json: None,
            module_graph_complete: false,
            module_graph_absent: false,
            root_mapping: None,
            scoped_sources: ScopedSources::default(),
            output_base: None,
        },
        PreparedRules::default(),
    )
    .map(|(data, _)| data)
}

fn hash_targets_with_digests(
    options: &HashOptions,
    queried: QueriedTargets,
    definition_digests: PreparedRules,
) -> Result<(HashFileData, GenerationTimings)> {
    let QueriedTargets {
        registration_hashes: _,
        supplier_hashes: _,
        targets,
        verification,
        configured_roots,
        module_graph_json,
        module_graph_complete,
        module_graph_absent,
        root_mapping,
        scoped_sources,
        output_base,
    } = queried;
    let hash_started = Instant::now();
    let mut external_resolver =
        ExternalRepoResolver::new(&options.bazel, root_mapping, output_base)?;
    external_resolver.scoped_sources = scoped_sources;
    let module_graph_started = Instant::now();
    let module_graph_json = match module_graph_json {
        Some(json) => Some(json),
        None if module_graph_absent => None,
        None => options.bazel.module_graph_json(),
    };
    let verification = verification.filter(|_| {
        module_graph_complete
            && module_graph_json
                .as_deref()
                .is_some_and(crate::module_graph::usable_module_graph)
    });
    options.bazel.check_cancelled()?;
    let module_graph_millis = elapsed_millis(module_graph_started);
    let data = hash_targets_with_environment(
        options,
        targets,
        definition_digests,
        external_resolver,
        module_graph_json,
        configured_roots,
        verification,
    )?;
    let timings = GenerationTimings {
        bazel_query_millis: 0,
        module_graph_millis,
        target_hash_millis: elapsed_millis(hash_started).saturating_sub(module_graph_millis),
    };
    Ok((data, timings))
}

fn hash_targets_with_environment(
    options: &HashOptions,
    targets: Vec<Target>,
    definition_digests: PreparedRules,
    external_resolver: ExternalRepoResolver,
    module_graph_json: Option<String>,
    configured_roots: Option<BTreeMap<String, String>>,
    verification: Option<VerifiedQuery>,
) -> Result<HashFileData> {
    if options.partial_tree.is_some() && options.bazel.use_cquery {
        bail!("partial graph mode does not support --useCquery");
    }
    let mut verification = verification
        .map(|query| ConfiguredCoverage::new(query, &targets, &definition_digests, options));
    let mut source_hasher = SourceHasher {
        fine_grained_index: OnceLock::new(),
        workspace: &options.bazel.workspace,
        tree: options.partial_tree.as_deref(),
        content_hashes: options.content_hashes.as_ref(),
        modified_filepaths: &options.modified_filepaths,
        fine_grained_external_repos: options
            .bazel
            .fine_grained_external_repos
            .iter()
            .map(|name| name.trim_start_matches('@').to_owned())
            .chain(
                external_resolver
                    .scoped_sources
                    .repositories
                    .iter()
                    .cloned(),
            )
            .collect(),
        external_resolver,
    };
    if !options.bazel.use_cquery
        && options.bazel.isolated_dependency_root.is_none()
        && !options.bazel.fine_grained_external_repos.is_empty()
        && (options.partial_tree.is_some() || options.content_hashes.is_none())
        && options.modified_filepaths.is_empty()
    {
        source_hasher
            .external_resolver
            .scoped_sources
            .queried_files
            .extend(
                targets
                    .iter()
                    .filter_map(|target| target.source_file.as_option())
                    .filter(|source| !is_main_repo(&source.name))
                    .map(|source| source.name.clone()),
            );
    }
    let seed_hash = hash_seed_files(&options.bazel.workspace, &options.seed_filepaths)?;
    let has_instantiation_stacks = targets.iter().any(|target| {
        target.r#type == target::Discriminator::Rule
            && target
                .rule
                .as_option()
                .is_some_and(|rule| !rule.instantiation_stack.is_empty())
    });
    let package_bzl_seeds = if has_instantiation_stacks {
        source_hasher.record_stack_sources(&targets, options.bazel.use_cquery)?;
        BTreeMap::new()
    } else {
        package_bzl_seeds(&targets, &source_hasher)?
    };
    let mut recorder = options
        .partial_tree
        .is_some()
        .then(|| RecipeRecorder::new(seed_hash, !has_instantiation_stacks));

    let PreparedRules {
        mut ids,
        mut prepared,
        ordinary_inputs,
    } = definition_digests;
    ids.reserve(targets.len().saturating_sub(ids.len()));
    let mut slots = Vec::with_capacity(targets.len());
    slots.resize_with(ids.len(), LabelSlot::default);
    let mut rules = Labels {
        ids,
        slots,
        ordinary_inputs,
    };
    let mut decoded_rules = Vec::<(String, Rule)>::new();
    let mut source_targets = Vec::new();
    let mut hash_targets = Vec::with_capacity(targets.len());
    for target in targets {
        match target.r#type {
            target::Discriminator::Rule => {
                if let Some(rule) = target.rule.into_option() {
                    hash_targets.push(HashTarget::Rule(rule.name.clone()));
                    // Generated targets are prehashed and deduplicated; raw callers provide no
                    // digests and retain the ordered fallback below, including duplicate names.
                    if let Some((id, prepared)) = rules
                        .ids
                        .get(&rule.name)
                        .and_then(|&id| prepared.get_mut(id)?.take().map(|value| (id, value)))
                    {
                        rules.slots[id].rule = Some(Rc::new(RuleNode::new(rule, prepared)));
                    } else {
                        if let Some(id) = rules.ids.get(&rule.name) {
                            rules.ordinary_inputs.remove(id);
                        }
                        decoded_rules.push((rule.name.clone(), rule));
                    }
                }
            }
            target::Discriminator::GeneratedFile => {
                if let Some(file) = target.generated_file.into_option() {
                    hash_targets.push(HashTarget::Generated {
                        name: file.name,
                        generating_rule: file.generating_rule,
                    });
                }
            }
            target::Discriminator::SourceFile => {
                if let Some(source) = target.source_file.into_option() {
                    let name = source.name;
                    if let Some(recorder) = &mut recorder {
                        recorder.record_source(&name, &source.subinclude);
                    }
                    hash_targets.push(HashTarget::Source(name.clone()));
                    source_targets.push(SourceTarget {
                        name,
                        subincludes: source.subinclude,
                    });
                }
            }
            _ => {}
        }
    }
    drop(prepared);
    let observe_repository_inputs = options.partial_tree.is_none()
        && options.content_hashes.is_none()
        && options.modified_filepaths.is_empty()
        && !options.bazel.use_cquery;
    // Both strict inventories must agree when they observe the same InputFile.
    let mut source_observations = HashMap::<&str, Option<&AliasSource>>::new();
    if observe_repository_inputs {
        let scoped = &source_hasher.external_resolver.scoped_sources;
        for source in scoped
            .alias_sources
            .values()
            .chain(scoped.filegroup_sources.values())
        {
            let AliasSource {
                label,
                location: _,
                visibility: _,
            } = source;
            match source_observations.entry(label.as_str()) {
                Entry::Vacant(entry) => {
                    entry.insert(Some(source));
                }
                Entry::Occupied(mut entry) => {
                    if *entry.get() != Some(source) {
                        entry.insert(None);
                    }
                }
            }
        }
    }
    let physical = hash_pool().install(|| {
        source_targets
            .into_par_iter()
            .map(|source| {
                let seed = source_seed(&source);
                let observation = verification
                    .as_ref()
                    .and_then(|coverage| {
                        Some((
                            coverage.canonical_workspace.as_deref()?,
                            coverage.source_locations.get(&source.name)?.as_deref()?,
                        ))
                    })
                    .or_else(|| {
                        source_observations
                            .get(source.name.as_str())
                            .and_then(|source| *source)
                            .map(|source| (source_hasher.workspace, source.location.as_str()))
                    });
                source_hasher
                    .digest_source_with_observation(
                        &source.name,
                        &seed,
                        options.bazel.use_cquery,
                        observation,
                    )
                    .map(|(digest, observed)| (source.name, digest, observed))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    if let Some(recorder) = &mut recorder {
        // Evaluation reads main-repository sources from the git tree, which has no external
        // repository's files; keep what was read from disk. An unresolved label's empty digest
        // is what evaluation computes anyway, so it is left out.
        let unresolved: DigestBytes = Sha256::digest([]).into();
        for (label, digest, _) in &physical {
            if !is_main_repo(label) && *digest != unresolved {
                recorder.record_external_source(label, *digest);
            }
        }
    }
    // Alias acquisition returns external sources outside the fine-grained repositories, which
    // are not read with a content map. Each hashes to the same constant, so its entry carries no
    // change information. Rule digests still read it from its slot, and partial evaluation needs
    // every source as a target.
    let unresolved_external_sources = if options.bazel.use_cquery
        || options.bazel.fine_grained_external_repos.is_empty()
        || options.bazel.isolated_dependency_root.is_some()
        || options.partial_tree.is_some()
    {
        HashSet::new()
    } else {
        let unresolved: DigestBytes = Sha256::digest([]).into();
        physical
            .iter()
            .filter(|(label, digest, _)| !is_main_repo(label) && *digest == unresolved)
            .map(|(label, _, _)| label.clone())
            .collect()
    };
    let mut source_digests = Vec::with_capacity(physical.len());
    let mut observed_sources = HashSet::new();
    for (label, digest, observed) in physical {
        if observed {
            if let Some(coverage) = &mut verification {
                coverage.observed_sources.insert(label.clone());
            } else if source_observations.contains_key(label.as_str()) {
                observed_sources.insert(label.clone());
            }
        }
        rules.slot(label).set_source(&mut source_digests, digest);
    }
    if options.bazel.verbose {
        if let Some(coverage) = &verification {
            let mut gaps = coverage
                .nodes
                .iter()
                .filter(|(key, node)| {
                    !node.covered
                        || (matches!(node.kind, CoverageKind::Source)
                            && !coverage.observed_sources.contains(*key))
                })
                .collect::<Vec<_>>();
            gaps.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
            let first = gaps
                .iter()
                .take(8)
                .map(|(key, node)| {
                    if node.covered {
                        format!(
                            "{key}: source location {:?} was not observed",
                            coverage.source_locations.get(*key)
                        )
                    } else {
                        format!("{key}: input or context was not verified")
                    }
                })
                .collect::<Vec<_>>();
            eprintln!(
                "[Info] configured verification has {} direct gaps; first: {:?}",
                gaps.len(),
                first
            );
        }
    }
    let processed_rules = hash_pool().install(|| {
        decoded_rules
            .into_par_iter()
            .map(|(name, rule)| {
                let definition_digest = rule_definition_digest(&rule, &options.ignored_attributes);
                let loading_inputs = partial_loading_inputs(options, &rule);
                (
                    name,
                    rule,
                    PreparedRule {
                        definition_digest,
                        repository_inputs: None,
                        loading_inputs,
                    },
                )
            })
            .collect::<Vec<_>>()
    });

    for (name, rule, prepared) in processed_rules {
        rules.slot(name).rule = Some(Rc::new(RuleNode::new(rule, prepared)));
    }
    // Fold each returned source into the existing hub once. Using the source
    // digests directly avoids cycles from a member's BUILD back to the hub.
    if !source_hasher
        .external_resolver
        .scoped_sources
        .repositories
        .is_empty()
    {
        let root = options
            .bazel
            .isolated_dependency_root
            .as_deref()
            .expect("bound root");
        let name = format!("//external:{}", root.trim_start_matches('@'));
        let hub_definition = rules
            .get_mut(&name)
            .and_then(|slot| slot.rule.as_mut())
            .and_then(Rc::get_mut)
            .with_context(|| format!("--isolatedDependencyRoot: missing synthetic root {name}"))?
            .prepared
            .definition_digest;
        let files: BTreeMap<_, _> = rules
            .iter()
            .filter_map(|(label, slot)| Some((label, slot.source(&source_digests)?)))
            .filter(|(label, _)| {
                label
                    .trim_start_matches('@')
                    .split_once("//")
                    .is_some_and(|(repo, _)| {
                        !repo.is_empty()
                            && source_hasher
                                .external_resolver
                                .scoped_sources
                                .repositories
                                .contains(repo)
                    })
            })
            .collect();
        let mut digest = Sha256::new();
        digest.update(hub_definition);
        for (label, bytes) in files {
            digest.update((label.len() as u64).to_le_bytes());
            digest.update(label.as_bytes());
            digest.update(bytes);
        }
        digest.update(b"repository inputs");
        for label in &source_hasher
            .external_resolver
            .scoped_sources
            .repository_inputs
        {
            digest.update((label.len() as u64).to_le_bytes());
            digest.update(label.as_bytes());
            digest.update(repository_input_digest(
                options.bazel.workspace.as_path(),
                &source_hasher.external_resolver.output_base,
                label,
            )?);
        }
        rules
            .get_mut(&name)
            .and_then(|slot| slot.rule.as_mut())
            .and_then(Rc::get_mut)
            .expect("validated unique root")
            .prepared
            .definition_digest = digest.finalize().into();
    }
    // An already captured mapping can be reused without a new Bazel call.
    // Configured inputs retain their on-demand lookup.
    if !options.bazel.use_cquery
        && (source_hasher.external_resolver.repo_mapping.get().is_some()
            || (!observed_sources.is_empty()
                && source_hasher.external_resolver.root_mapping.is_some()))
    {
        let mapping = source_hasher.external_resolver.canonical_repo_nodes();
        let fine = &options.bazel.fine_grained_external_repos;
        let views = if observe_repository_inputs {
            let mut qualified = rules.bind_alias_sources(
                &source_hasher.external_resolver.scoped_sources.alias_sources,
                &observed_sources,
                fine,
                mapping,
            );
            rules.bind_filegroup_inputs(
                &source_hasher.external_resolver.scoped_sources.filegroups,
                &source_hasher
                    .external_resolver
                    .scoped_sources
                    .filegroup_parents,
                &source_observations,
                &observed_sources,
                &options.ignored_attributes,
                &mut qualified,
            );
            rules.repository_views(&qualified, fine, mapping, &mut hash_targets)
        } else {
            RepositoryViews::default()
        };
        rules.prepare_inputs(
            fine,
            mapping,
            &views,
            &source_hasher
                .external_resolver
                .scoped_sources
                .toolchain_declarations,
        );
    }

    let mut label_instances = None;
    for target in &hash_targets {
        let HashTarget::Generated {
            name,
            generating_rule,
        } = target
        else {
            continue;
        };
        let rule = rules
            .get(generating_rule)
            .and_then(|slot| slot.rule.as_ref())
            .or_else(|| {
                label_instances
                    .get_or_insert_with(|| {
                        configured_label_instances(
                            rules
                                .iter()
                                .filter_map(|(key, slot)| slot.rule.as_ref().map(|_| key)),
                        )
                    })
                    .get(target_label(generating_rule))
                    .and_then(|keys| keys.first())
                    .and_then(|key| rules.get(key)?.rule.as_ref())
            })
            .cloned()
            .ok_or_else(|| anyhow!("Unexpected generating rule {generating_rule}"))?;
        if let Some(recorder) = &mut recorder {
            recorder.record_generated(name, &rule.rule.name);
        }
        let slot = rules.slot(name.clone());
        if let Some(previous) = slot.rule.replace(rule) {
            if &previous.rule.name == name && slot.replaced_canonical.is_none() {
                slot.replaced_canonical = Some(previous);
            }
        }
        if let (Some(index), (label, Some(_))) = (&mut label_instances, split_configured(name)) {
            let instances = index.entry(label.to_owned()).or_default();
            if let Err(position) = instances.binary_search(name) {
                instances.insert(position, name.clone());
            }
        }
    }

    if let Some(recorder) = &mut recorder {
        // What repository rules read from the workspace while the graph loads: named by their
        // attributes, and recorded by Bazel in the repository marker files of everything it
        // fetched. A change to any of it forces a full generation.
        for node in rules.slots.iter().filter_map(|slot| slot.rule.as_ref()) {
            recorder.record_loading_inputs(node.prepared.loading_inputs.iter().cloned());
        }
        recorder.record_loading_inputs(partial::marker_loading_inputs(
            &source_hasher.external_resolver.output_base,
        ));
    }
    let mut context = HashContext {
        options,
        source_hasher: &source_hasher,
        verification: verification.as_ref().map(VerificationState::new),
        source_digests,
        rules,
        label_instances,
        repository_input_digests: HashMap::new(),
        seed_hash,
        package_bzl_seeds,
        bzl_digests: HashMap::new(),
        always_affected_seed: unique_invocation_seed(),
        components: Components::default(),
        recorder,
        fine_grained_inputs: Default::default(),
    };
    // `--order_output=no` makes the query order arbitrary. Keep output and fallback resolution
    // deterministic even though component digests are independent of their entry point.
    hash_targets.sort_by(|left, right| left.label().cmp(right.label()));
    let mut digests = Vec::with_capacity(hash_targets.len());
    for target in hash_targets {
        let (key, kind, digest) = match target {
            HashTarget::Rule(key) => {
                let digest = context.rule_digest(&key, &mut Vec::new())?;
                (key, "Rule", digest)
            }
            HashTarget::RepositoryDefinition(key) => {
                let digest = context.rule_digest(&key, &mut Vec::new())?;
                (key, REPOSITORY_DEFINITION_KIND, digest)
            }
            HashTarget::Generated {
                name,
                generating_rule,
            } => {
                let mut digest = context.rule_digest(&generating_rule, &mut Vec::new())?;
                if let Some(state) = &mut context.verification {
                    let verified = state.coverage.resolved_context(
                        &name,
                        &name,
                        &generating_rule,
                        state.contexts.get(&generating_rule).copied(),
                    );
                    if let Some(verified) = verified {
                        state.contexts.insert(name.clone(), verified);
                    }
                }
                digest.deps = options.track_deps.then(|| Rc::new(vec![generating_rule]));
                (name, "GeneratedFile", digest)
            }
            HashTarget::Source(label) => {
                let mut hasher = Sha256::new();
                if let Some(digest) = context
                    .rules
                    .get(&label)
                    .and_then(|slot| slot.source(&context.source_digests))
                {
                    hasher.update(digest);
                }
                hasher.update(context.seed_hash);
                if let Some(seed) = context.package_bzl_seeds.get(label_package(&label)) {
                    hasher.update(seed);
                }
                let digest = hasher.finalize().into();
                if let Some(state) = &mut context.verification {
                    if let Some(verified) = state.coverage.source_context(&label) {
                        state.contexts.insert(label.clone(), verified);
                    }
                }
                (
                    label,
                    "SourceFile",
                    TargetDigest {
                        overall: digest,
                        direct: digest,
                        deps: None,
                    },
                )
            }
        };
        digests.push((key, kind, digest));
    }
    if !unresolved_external_sources.is_empty() {
        retain_resolved_sources(&mut digests, &unresolved_external_sources);
    }
    let recorder = context.recorder.take();
    let verified_contexts = context.verification.take().map(|state| {
        debug_assert!(state.pending.is_empty());
        state.contexts
    });
    drop(context);
    if configured_roots.is_some() != options.bazel.cquery_root_expression.is_some() {
        bail!("configured-root hashing requires Bazel-resolved roots for the requested mode");
    }
    let (mut hashes, dep_edges, configured_roots) = if let Some(roots) = configured_roots {
        let verified_roots = verified_contexts.map(|contexts| {
            roots
                .iter()
                .filter(|(label, _)| {
                    is_main_repo(label)
                        && !crate::bazel::main_repo_label_key(label).starts_with("//external:")
                })
                .filter_map(|(label, key)| {
                    contexts
                        .get(key)
                        .map(|context| (label.clone(), hex::encode(context)))
                })
                .collect()
        });
        let configured = configured_root_hashes(digests, options.track_deps, &roots)?;
        (
            configured.roots,
            configured.dep_edges,
            Some(ConfiguredRoots {
                verified_roots,
                roots,
                hashes: configured.instances,
            }),
        )
    } else {
        let (hashes, dep_edges) = aggregate_by_label(digests, options.track_deps);
        (hashes, dep_edges, None)
    };
    let mut partial = None;
    if let (Some(recorder), Some(tree)) = (recorder, &options.partial_tree) {
        // The traversal above only recorded the recipes; the hashes an entry in this mode
        // carries are what evaluating them yields, so a later derivation from this entry
        // computes exactly the same values.
        let recipes = recorder.finish();
        let targets = hashes
            .iter()
            .map(|(label, hash)| (label.clone(), hash.kind.clone()))
            .collect();
        hashes = partial::evaluate(&recipes, &targets, tree)?;
        partial = Some(recipes);
    }
    Ok(HashFileData {
        observed_toolchains: None,
        hashes,
        configured_roots,
        module_graph_json,
        dependency_fingerprint: None,
        dep_edges,
        partial,
        tree: options
            .partial_tree
            .as_ref()
            .and_then(|tree| tree.id().map(str::to_owned)),
    })
}

struct ConfiguredCoverage {
    nodes: HashMap<String, CoverageNode>,
    canonical_workspace: Option<PathBuf>,
    source_locations: BTreeMap<String, Option<String>>,
    observed_sources: HashSet<String>,
}

struct VerificationState<'a> {
    coverage: &'a ConfiguredCoverage,
    /// Contexts awaiting the normal component traversal's completion.
    pending: HashMap<String, DigestBytes>,
    /// Completed contexts, keyed by the exact configured identity.
    contexts: HashMap<String, DigestBytes>,
}

impl<'a> VerificationState<'a> {
    fn new(coverage: &'a ConfiguredCoverage) -> Self {
        Self {
            coverage,
            pending: HashMap::new(),
            contexts: HashMap::new(),
        }
    }
}

struct CoverageNode {
    inputs: Vec<String>,
    covered: bool,
    kind: CoverageKind,
}

enum CoverageKind {
    Rule(Option<DigestBytes>),
    Generated(String),
    Source,
    Unresolved,
}

impl ConfiguredCoverage {
    /// Relates every prerequisite in the full verification view to the exact input the normal
    /// configured hash consumes. Source edges are retained here before hashing folds their bytes
    /// into the parent and removes those edges from the distance graph.
    fn new(
        query: VerifiedQuery,
        targets: &[Target],
        prepared: &PreparedRules,
        options: &HashOptions,
    ) -> Self {
        let mut normal = HashMap::new();
        for target in targets {
            let Some(key) = target_name(target) else {
                continue;
            };
            match normal.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(Some(target));
                }
                Entry::Occupied(mut entry) => {
                    entry.insert(None);
                }
            }
        }
        let mut nodes = HashMap::with_capacity(query.targets.len() + query.aspects.len());
        for target in query.targets {
            let Some(key) = target_name(&target).map(str::to_owned) else {
                continue;
            };
            let normal = normal.get(key.as_str()).copied().flatten();
            let definition = || {
                prepared
                    .ids
                    .get(&key)
                    .and_then(|&id| prepared.prepared.get(id))
                    .and_then(Option::as_ref)
                    .map(|rule| rule.definition_digest)
            };
            let node = match target.r#type {
                target::Discriminator::PackageGroup => {
                    let Some(group) = target.package_group.into_option() else {
                        continue;
                    };
                    let rule = crate::bazel::package_group_rule(&group);
                    let digest = rule_definition_digest(&rule, &options.ignored_attributes);
                    CoverageNode {
                        covered: definition() == Some(digest)
                            && normal
                                .and_then(|target| target.rule.as_option())
                                .is_some_and(|normal| {
                                    normal.configured_rule_input == rule.configured_rule_input
                                }),
                        inputs: group.included_package_group,
                        kind: CoverageKind::Rule(Some(digest)),
                    }
                }
                target::Discriminator::Rule => {
                    let Some(rule) = target.rule.as_option() else {
                        continue;
                    };
                    let inputs = rule
                        .configured_rule_input
                        .iter()
                        .map(encode_configured_input)
                        .collect::<Vec<_>>();
                    let normal_inputs =
                        normal
                            .and_then(|target| target.rule.as_option())
                            .map(|rule| {
                                rule.configured_rule_input
                                    .iter()
                                    .map(encode_configured_input)
                                    .collect::<HashSet<_>>()
                            });
                    // The verification query requests definition stacks. A Starlark rule's
                    // implementation digest must be among the attributes the normal hash used.
                    let definition_observed = rule.definition_stack.is_empty()
                        || rule.attribute.iter().any(|attribute| {
                            attribute.name == "$rule_implementation_hash"
                                && attribute.r#type
                                    == crate::proto::blaze_query::attribute::Discriminator::String
                                && attribute.string_value.as_ref().is_some_and(|digest| {
                                    !digest.is_empty()
                                        && digest.len() % 2 == 0
                                        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                                })
                        });
                    let context = verified_rule_context(rule);
                    CoverageNode {
                        covered: definition_observed
                            && rule.default_setting.is_empty()
                            && context.is_some()
                            && definition()
                                == Some(rule_definition_digest(rule, &options.ignored_attributes))
                            && normal_inputs.is_some_and(|normal| {
                                inputs.iter().all(|input| normal.contains(input))
                            }),
                        inputs,
                        kind: CoverageKind::Rule(context),
                    }
                }
                target::Discriminator::GeneratedFile => {
                    let Some(file) = target.generated_file.as_option() else {
                        continue;
                    };
                    CoverageNode {
                        inputs: vec![file.generating_rule.clone()],
                        covered: normal
                            .and_then(|target| target.generated_file.as_option())
                            .is_some_and(|normal| normal.generating_rule == file.generating_rule),
                        kind: CoverageKind::Generated(file.generating_rule.clone()),
                    }
                }
                target::Discriminator::SourceFile => {
                    let Some(source) = target.source_file.as_option() else {
                        continue;
                    };
                    CoverageNode {
                        inputs: Vec::new(),
                        covered: source.subinclude.is_empty()
                            && source.feature.is_empty()
                            && source.package_contains_errors != Some(true)
                            && normal
                                .and_then(|target| target.source_file.as_option())
                                .is_some_and(|normal| normal.subinclude == source.subinclude),
                        kind: CoverageKind::Source,
                    }
                }
                _ => continue,
            };
            let mut node = node;
            node.inputs.sort_unstable();
            node.inputs.dedup();
            match nodes.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(node);
                }
                Entry::Occupied(mut entry) => entry.get_mut().covered = false,
            }
        }
        for mut aspect in query.aspects {
            aspect.inputs.sort_unstable();
            aspect.inputs.dedup();
            nodes.insert(
                aspect.key,
                CoverageNode {
                    inputs: aspect.inputs,
                    covered: false,
                    kind: CoverageKind::Unresolved,
                },
            );
        }
        Self {
            nodes,
            canonical_workspace: fs::canonicalize(&options.bazel.workspace).ok(),
            source_locations: query.source_locations,
            observed_sources: HashSet::new(),
        }
    }

    fn rule_context(&self, key: &str) -> Option<DigestBytes> {
        let node = self.nodes.get(key).filter(|node| node.covered)?;
        match &node.kind {
            CoverageKind::Rule(context) => *context,
            _ => None,
        }
    }

    fn requires(&self, parent: &str, input: &str) -> bool {
        self.nodes.get(parent).is_some_and(|node| {
            node.inputs
                .binary_search_by(|key| key.as_str().cmp(input))
                .is_ok()
        })
    }

    fn source_context(&self, key: &str) -> Option<DigestBytes> {
        (self.observed_sources.contains(key)
            && self
                .nodes
                .get(key)
                .is_some_and(|node| node.covered && matches!(node.kind, CoverageKind::Source)))
        .then(|| Sha256::digest(b"verified source context\0").into())
    }

    fn resolved_context(
        &self,
        input: &str,
        resolved: &str,
        canonical: &str,
        context: Option<DigestBytes>,
    ) -> Option<DigestBytes> {
        let node = self.nodes.get(input).filter(|node| node.covered)?;
        let exact = match &node.kind {
            CoverageKind::Rule(_) => resolved == input && canonical == input,
            CoverageKind::Generated(generator) => resolved == input && canonical == generator,
            _ => false,
        };
        exact.then_some(context).flatten()
    }
}

/// Rule context outside the normal digest. Keeping it separate preserves ordinary comparisons
/// when only one endpoint has verification data.
fn verified_rule_context(rule: &Rule) -> Option<DigestBytes> {
    let location = starlark_stack_path(rule.location.as_deref()?);
    let build_file = Path::new(location).file_name()?.to_str()?;
    if !matches!(build_file, "BUILD" | "BUILD.bazel") {
        return None;
    }
    let class = rule
        .rule_class_key
        .as_deref()
        .filter(|key| !key.is_empty())?;
    let encoded = serde_json::to_vec(&(class, build_file)).ok()?;
    Some(Sha256::digest(encoded).into())
}

/// Groups the keys that carry a configuration checksum by label, each group sorted.
fn configured_label_instances<'a>(
    keys: impl Iterator<Item = &'a String>,
) -> HashMap<String, Vec<String>> {
    let mut instances = HashMap::<String, Vec<String>>::new();
    for key in keys {
        if let (label, Some(_)) = split_configured(key) {
            instances
                .entry(label.to_owned())
                .or_default()
                .push(key.clone());
        }
    }
    for keys in instances.values_mut() {
        keys.sort_unstable();
    }
    instances
}

struct ConfiguredRootHashes {
    roots: BTreeMap<String, TargetHash>,
    instances: BTreeMap<String, TargetHash>,
    dep_edges: BTreeMap<String, Vec<String>>,
}

/// Retains configured instances and reports each Bazel-resolved root under its bare label.
/// A root uses its instance's immediate children, preserving cause distances without a new hop.
fn configured_root_hashes(
    digests: Vec<(String, &'static str, TargetDigest)>,
    track_deps: bool,
    roots: &BTreeMap<String, String>,
) -> Result<ConfiguredRootHashes> {
    let mut instances = BTreeMap::new();
    let mut dep_edges = BTreeMap::new();
    for (key, kind, digest) in digests {
        let hash = TargetHash {
            kind: kind.to_owned(),
            hash: digest.overall.into(),
            direct_hash: digest.direct.into(),
        };
        if instances.insert(key.clone(), hash).is_some() {
            bail!("duplicate configured target key {key}");
        }
        if track_deps {
            dep_edges.insert(
                key,
                digest.deps.map(Rc::unwrap_or_clone).unwrap_or_default(),
            );
        }
    }
    let mut hashes = BTreeMap::new();
    for (label, key) in roots {
        let hash = instances
            .get(key)
            .with_context(|| format!("configured root {label} was not returned as {key}"))?
            .clone();
        if label != key && instances.contains_key(label) {
            bail!("configured root view collides with target {label}");
        }
        hashes.insert(label.clone(), hash);
        if track_deps && label != key {
            dep_edges.insert(
                label.clone(),
                dep_edges.get(key).cloned().unwrap_or_default(),
            );
        }
    }
    Ok(ConfiguredRootHashes {
        roots: hashes,
        instances,
        dep_edges,
    })
}

/// Folds per-key digests into the per-label hashes the hash file is keyed by.
///
/// A label hashed once (every target of a plain query, and most of a cquery) keeps its
/// digest as is, so hash files do not change where nothing was collapsed. A label with
/// several configured instances hashes all of them, in key order, so a change reaching any
/// instance changes the label, and its dependency edges are the union of its instances'.
/// Drops the entries of unresolved external sources, except one for any canonical repository
/// that would otherwise have no entry: module changes find the repositories to query in the
/// hash file's labels.
fn retain_resolved_sources(
    digests: &mut Vec<(String, &'static str, TargetDigest)>,
    unresolved: &HashSet<String>,
) {
    fn canonical_repo(label: &str) -> Option<&str> {
        label
            .strip_prefix("@@")
            .and_then(|label| label.split_once("//"))
            .map(|(repo, _)| repo)
            .filter(|repo| !repo.is_empty())
    }
    let mut represented = digests
        .iter()
        .filter(|(key, _, _)| !unresolved.contains(key))
        .filter_map(|(key, _, _)| canonical_repo(key).map(str::to_owned))
        .collect::<HashSet<_>>();
    digests.retain(|(key, _, _)| {
        !unresolved.contains(key)
            || canonical_repo(key).is_some_and(|repo| represented.insert(repo.to_owned()))
    });
}

fn aggregate_by_label(
    digests: Vec<(String, &'static str, TargetDigest)>,
    track_deps: bool,
) -> (BTreeMap<String, TargetHash>, BTreeMap<String, Vec<String>>) {
    // Hash traversal visits full keys in order. If the resulting labels are strictly
    // increasing, each has one instance and both output maps can be built in order.
    if digests.is_sorted_by(|a, b| target_label(&a.0) < target_label(&b.0)) {
        let mut instances = Vec::with_capacity(1);
        let mut edges = Vec::with_capacity(if track_deps { digests.len() } else { 0 });
        let hashes = digests
            .into_iter()
            .map(|instance| {
                instances.push(instance);
                let (label, hash, deps) = label_hash(&mut instances);
                if track_deps {
                    edges.push((label.clone(), deps));
                }
                (label, hash)
            })
            .collect();
        return (hashes, edges.into_iter().collect());
    }
    let mut digests = digests
        .into_iter()
        .map(|(key, kind, digest)| (target_label(&key).len(), key, kind, digest))
        .collect::<Vec<_>>();
    digests.sort_by(|a, b| a.1[..a.0].cmp(&b.1[..b.0]).then_with(|| a.1.cmp(&b.1)));
    let mut hashes = BTreeMap::new();
    let mut dep_edges = BTreeMap::new();
    let mut insert_label = |instances: &mut Vec<_>| {
        let (label, hash, deps) = label_hash(instances);
        if track_deps {
            dep_edges.insert(label.clone(), deps);
        }
        hashes.insert(label, hash);
    };
    let mut instances = Vec::<(String, &'static str, TargetDigest)>::new();
    for (label_length, key, kind, digest) in digests {
        if instances
            .last()
            .is_some_and(|last| target_label(&last.0) != &key[..label_length])
        {
            insert_label(&mut instances);
        }
        instances.push((key, kind, digest));
    }
    if !instances.is_empty() {
        insert_label(&mut instances);
    }
    (hashes, dep_edges)
}

fn label_hash(
    instances: &mut Vec<(String, &'static str, TargetDigest)>,
) -> (String, TargetHash, Vec<String>) {
    let mut label = std::mem::take(&mut instances[0].0);
    label.truncate(target_label(&label).len());
    let kind = instances[0].1;
    let (overall, direct) = if let [(_, _, digest)] = instances.as_slice() {
        (digest.overall, digest.direct)
    } else {
        let mut overall = Sha256::new();
        let mut direct = Sha256::new();
        for (_, _, digest) in instances.iter() {
            overall.update(digest.overall);
            direct.update(digest.direct);
        }
        (overall.finalize().into(), direct.finalize().into())
    };
    let mut edge_lists = instances
        .drain(..)
        .filter_map(|(_, _, digest)| digest.deps)
        .map(Rc::unwrap_or_clone);
    let mut deps = edge_lists.next().unwrap_or_default();
    for mut edges in edge_lists {
        deps.append(&mut edges);
    }
    for dependency in &mut deps {
        dependency.truncate(target_label(dependency).len());
    }
    // Plain-query rule inputs are normally already unique and in label order.
    if !deps.is_sorted_by(|left, right| left < right) {
        let mut seen = HashSet::new();
        deps.retain(|dependency| seen.insert(dependency.clone()));
    }
    (
        label,
        TargetHash {
            kind: kind.to_owned(),
            hash: overall.into(),
            direct_hash: direct.into(),
        },
        deps,
    )
}

#[derive(Default)]
struct PreparedRules {
    ids: HashMap<String, usize>,
    prepared: Vec<Option<PreparedRule>>,
    /// Complete ordinary module inputs, stored only for their prepared repository rule.
    ordinary_inputs: HashMap<usize, Vec<String>>,
}

impl Extend<(String, PreparedRule, Option<Vec<String>>)> for PreparedRules {
    fn extend<I: IntoIterator<Item = (String, PreparedRule, Option<Vec<String>>)>>(
        &mut self,
        rules: I,
    ) {
        let Self {
            ids,
            prepared: slots,
            ordinary_inputs,
        } = self;
        for (name, prepared, ordinary) in rules {
            let id = match ids.entry(name) {
                Entry::Vacant(entry) => {
                    let id = slots.len();
                    slots.push(Some(prepared));
                    entry.insert(id);
                    id
                }
                Entry::Occupied(entry) => {
                    let id = *entry.get();
                    slots[id] = Some(prepared);
                    ordinary_inputs.remove(&id);
                    id
                }
            };
            if let Some(inputs) = ordinary {
                ordinary_inputs.insert(id, inputs);
            }
        }
    }
}

// Ordinals assigned during query prehashing survive the addition of sources and
// generated aliases. A slot's source can still be promoted during ordered DFS.
struct Labels {
    ids: HashMap<String, usize>,
    slots: Vec<LabelSlot>,
    ordinary_inputs: HashMap<usize, Vec<String>>,
}

/// Whether an ordinary repository input names another repository's node rather than a
/// main-repository target the repository's definition names.
fn is_repository_node(input: &str) -> bool {
    input.starts_with("//external:")
}

const REPOSITORY_DEFINITION_PREFIX: &str = "//external:__bazel_diff_repository_definition__/";

fn repository_definition_label(repository: &str) -> String {
    format!(
        "{REPOSITORY_DEFINITION_PREFIX}{}",
        hex::encode(repository.as_bytes())
    )
}

type QualifiedInputs<'a> = HashMap<usize, BTreeSet<&'a str>>;
type RepositoryViews<'a> = HashMap<usize, BTreeMap<&'a str, Arc<str>>>;

enum RepositoryDefinitionState {
    Visiting,
    Unavailable,
    Complete {
        label: String,
        definition_digest: DigestBytes,
        inputs: Vec<String>,
    },
}

impl Labels {
    /// Attach effective visibility to an observed literal alias destination and retain its
    /// exact operand for repository projection. The file digest is already a normal input.
    fn bind_alias_sources<'a>(
        &mut self,
        aliases: &'a HashMap<String, AliasSource>,
        observed: &HashSet<String>,
        fine: &BTreeSet<String>,
        mapping: &HashMap<String, String>,
    ) -> QualifiedInputs<'a> {
        let mut qualified = QualifiedInputs::new();
        let fine = &FineGrainedRepos::new(fine, mapping);
        for (
            name,
            AliasSource {
                label,
                visibility,
                location: _,
            },
        ) in aliases
        {
            if !observed.contains(label) {
                continue;
            }
            let Cow::Owned(_) = transform_external_input(label, fine, mapping) else {
                continue;
            };
            let Some(id) = self.ids.get(name) else {
                continue;
            };
            let id = *id;
            let Some(node) = self.slots[id].rule.as_mut().and_then(Rc::get_mut) else {
                continue;
            };
            if !node.rule.rule_input.contains(label) {
                continue;
            }
            let mut hasher = Sha256::new();
            hasher.update(b"native alias source visibility");
            hasher.update(node.prepared.definition_digest);
            for visibility in visibility {
                hasher.update((visibility.len() as u64).to_le_bytes());
                hasher.update(visibility.as_bytes());
            }
            node.prepared.definition_digest = hasher.finalize().into();
            qualified.entry(id).or_default().insert(label.as_str());
        }
        qualified
    }

    /// A native filegroup needs a strict native declaration, a matching ordinary definition,
    /// and an observed `InputFile` or complete filegroup for every input. The definition matches
    /// either the full declaration or a fresh caller-projected row with synthetic hash evidence.
    /// Cycles and other rule kinds remain unresolved. Native genrule parents additionally require
    /// complete direct children and an explicitly returned empty toolchains attribute.
    fn bind_filegroup_inputs<'a>(
        &mut self,
        filegroups: &'a BTreeMap<String, FilegroupWitness>,
        parents: &'a BTreeMap<String, FilegroupWitness>,
        sources: &HashMap<&str, Option<&AliasSource>>,
        observed: &HashSet<String>,
        ignored: &HashSet<String>,
        qualified: &mut QualifiedInputs<'a>,
    ) {
        if !ignored.is_empty() || observed.is_empty() {
            return;
        }
        let mut pending = filegroups
            .iter()
            .filter_map(|(name, witness)| {
                let rule = &witness.declaration;
                let id = self.ids.get(name)?;
                let id = *id;
                let node = self.slots[id].rule.as_ref()?;
                if Rc::strong_count(node) != 1
                    || rule.rule_class_key.as_deref() != Some("filegroup")
                    || node.rule.rule_class_key.as_deref() != Some("filegroup")
                    || !witness.matches_definition(node.prepared.definition_digest, ignored)
                {
                    return None;
                }
                let expected = rule.rule_input.iter().collect::<BTreeSet<_>>();
                let actual = node.rule.rule_input.iter().collect::<BTreeSet<_>>();
                (expected == actual).then_some((name.as_str(), (rule, id)))
            })
            .collect::<BTreeMap<_, _>>();
        let mut complete = BTreeSet::<&str>::new();
        loop {
            let ready = pending
                .iter()
                .filter_map(|(name, candidate)| {
                    let (rule, _) = candidate;
                    rule.rule_input
                        .iter()
                        .all(|input| {
                            complete.contains(input.as_str())
                                || (observed.contains(input)
                                    && sources.get(input.as_str()).is_some_and(Option::is_some)
                                    && self.get(input).is_some_and(|slot| slot.rule.is_none()))
                        })
                        .then_some(*name)
                })
                .collect::<Vec<_>>();
            if ready.is_empty() {
                break;
            }
            for name in ready {
                let (rule, id) = pending.remove(name).expect("ready filegroup");
                let visibility = rule
                    .rule_input
                    .iter()
                    .filter(|input| {
                        observed.contains(*input)
                            && self.get(input).is_some_and(|slot| slot.rule.is_none())
                    })
                    .filter_map(|input| {
                        let source = sources.get(input.as_str()).and_then(|source| *source)?;
                        Some((input, &source.visibility))
                    })
                    .collect::<BTreeMap<_, _>>();
                let node = self.slots[id]
                    .rule
                    .as_mut()
                    .and_then(Rc::get_mut)
                    .expect("unique filegroup owner");
                if !visibility.is_empty() {
                    let mut hasher = Sha256::new();
                    hasher.update(b"native filegroup source visibility");
                    hasher.update(node.prepared.definition_digest);
                    for (input, visibility) in visibility {
                        hasher.update((input.len() as u64).to_le_bytes());
                        hasher.update(input.as_bytes());
                        for label in visibility {
                            hasher.update((label.len() as u64).to_le_bytes());
                            hasher.update(label.as_bytes());
                        }
                    }
                    node.prepared.definition_digest = hasher.finalize().into();
                }
                qualified
                    .entry(id)
                    .or_default()
                    .extend(rule.rule_input.iter().map(String::as_str));
                complete.insert(name);
            }
        }
        for (name, witness) in parents {
            let parent = &witness.declaration;
            let Some(id) = self.ids.get(name) else {
                continue;
            };
            let id = *id;
            let Some(node) = self.slots[id].rule.as_ref() else {
                continue;
            };
            // Native genrule adds resolver requirements through this nonconfigurable attribute.
            if parent.rule_class_key.as_deref() != Some("genrule")
                || parent.rule_class != node.rule.rule_class
                || !witness.matches_definition(node.prepared.definition_digest, ignored)
                || !parent.attribute.iter().any(|attribute| {
                    attribute.name == "toolchains"
                        && attribute.r#type == AttributeKind::LabelList
                        && attribute.selector_list.as_option().is_none()
                        && attribute.string_list_value.is_empty()
                })
            {
                continue;
            }
            let expected = parent.rule_input.iter().collect::<BTreeSet<_>>();
            let actual = node.rule.rule_input.iter().collect::<BTreeSet<_>>();
            if expected != actual {
                continue;
            }
            // A Rule child can itself use a hidden compiler. Keep the fallback until every
            // direct input has a completed ordinary witness.
            if !parent.rule_input.iter().all(|input| {
                complete.contains(input.as_str())
                    || (observed.contains(input)
                        && sources.get(input.as_str()).is_some_and(Option::is_some)
                        && self.get(input).is_some_and(|slot| slot.rule.is_none()))
            }) {
                continue;
            }
            let forwarded = parent
                .attribute
                .iter()
                .filter(|attribute| {
                    matches!(attribute.name.as_str(), "srcs" | "tools")
                        && attribute.r#type == AttributeKind::LabelList
                        && attribute.selector_list.as_option().is_none()
                })
                .flat_map(|attribute| &attribute.string_list_value)
                .filter(|label| actual.contains(label) && complete.contains(label.as_str()))
                .map(String::as_str);
            qualified.entry(id).or_default().extend(forwarded);
        }
    }

    /// Build closed intrinsic repository views only for qualified occurrences. Every ordinary
    /// module child uses its own intrinsic view, so a real module edge cannot reintroduce the
    /// child's inferred generated members. An incomplete chain keeps the original occurrence.
    fn repository_views<'a>(
        &mut self,
        qualified: &QualifiedInputs<'a>,
        fine: &BTreeSet<String>,
        mapping: &HashMap<String, String>,
        targets: &mut Vec<HashTarget>,
    ) -> RepositoryViews<'a> {
        let mut requested = BTreeMap::<String, Vec<(usize, &str)>>::new();
        let fine = &FineGrainedRepos::new(fine, mapping);
        for (id, operands) in qualified {
            let Some(node) = self.slots.get(*id).and_then(|slot| slot.rule.as_ref()) else {
                continue;
            };
            for operand in operands {
                if !node
                    .rule
                    .rule_input
                    .iter()
                    .any(|input| input.as_str() == *operand)
                {
                    continue;
                }
                let Cow::Owned(repository) = transform_external_input(operand, fine, mapping)
                else {
                    continue;
                };
                requested
                    .entry(repository)
                    .or_default()
                    .push((*id, *operand));
            }
        }
        if requested.is_empty() {
            return RepositoryViews::default();
        }
        let (states, roots) = {
            let occupied = targets
                .iter()
                .filter_map(|target| {
                    let HashTarget::Generated {
                        name,
                        generating_rule: _,
                    } = target
                    else {
                        return None;
                    };
                    name.starts_with(REPOSITORY_DEFINITION_PREFIX)
                        .then_some(name.as_str())
                })
                .collect::<HashSet<_>>();
            let mut states = BTreeMap::new();
            let roots = requested
                .into_iter()
                .filter_map(|(repository, uses)| {
                    self.plan_repository_definition(&repository, &occupied, &mut states)
                        .then_some((repository, uses))
                })
                .collect::<BTreeMap<_, _>>();
            (states, roots)
        };
        let mut needed = BTreeSet::new();
        let mut pending = roots.keys().cloned().collect::<Vec<_>>();
        while let Some(repository) = pending.pop() {
            if !needed.insert(repository.clone()) {
                continue;
            }
            match states.get(&repository).expect("planned repository") {
                RepositoryDefinitionState::Complete {
                    label: _,
                    definition_digest: _,
                    inputs,
                } => pending.extend(
                    inputs
                        .iter()
                        .filter(|input| is_repository_node(input))
                        .cloned(),
                ),
                RepositoryDefinitionState::Visiting | RepositoryDefinitionState::Unavailable => {
                    unreachable!("closed repository graph")
                }
            }
        }
        let mut definitions = HashMap::new();
        for repository in needed {
            let (definition, definition_digest, inputs) =
                match states.get(&repository).expect("planned repository") {
                    RepositoryDefinitionState::Complete {
                        label,
                        definition_digest,
                        inputs,
                    } => (label, *definition_digest, inputs),
                    RepositoryDefinitionState::Visiting
                    | RepositoryDefinitionState::Unavailable => {
                        unreachable!("closed repository graph")
                    }
                };
            let inputs = inputs
                .iter()
                .map(|input| match states.get(input) {
                    // A main-repository target the definition names keeps its own node.
                    None if !is_repository_node(input) => input.clone(),
                    state => match state.expect("planned module child") {
                        RepositoryDefinitionState::Complete {
                            label,
                            definition_digest: _,
                            inputs: _,
                        } => label.clone(),
                        RepositoryDefinitionState::Visiting
                        | RepositoryDefinitionState::Unavailable => {
                            unreachable!("closed repository graph")
                        }
                    },
                })
                .collect();
            let rule = Rule {
                name: definition.clone(),
                rule_class: "repository_definition".into(),
                rule_input: inputs,
                ..Default::default()
            };
            let prepared = PreparedRule {
                definition_digest,
                repository_inputs: None,
                loading_inputs: Vec::new(),
            };
            self.slot(definition.clone()).rule = Some(Rc::new(RuleNode::new(rule, prepared)));
            targets.push(HashTarget::RepositoryDefinition(definition.clone()));
            definitions.insert(repository, Arc::<str>::from(definition.as_str()));
        }
        let mut views = RepositoryViews::new();
        for (repository, uses) in roots {
            let definition = definitions
                .get(&repository)
                .expect("installed repository view");
            for (id, operand) in uses {
                views
                    .entry(id)
                    .or_default()
                    .insert(operand, Arc::clone(definition));
            }
        }
        views
    }

    fn plan_repository_definition(
        &self,
        repository: &str,
        occupied: &HashSet<&str>,
        states: &mut BTreeMap<String, RepositoryDefinitionState>,
    ) -> bool {
        match states.entry(repository.to_owned()) {
            BTreeEntry::Vacant(entry) => {
                entry.insert(RepositoryDefinitionState::Visiting);
            }
            BTreeEntry::Occupied(entry) => {
                return match entry.get() {
                    RepositoryDefinitionState::Visiting
                    | RepositoryDefinitionState::Unavailable => false,
                    RepositoryDefinitionState::Complete {
                        label: _,
                        definition_digest: _,
                        inputs: _,
                    } => true,
                };
            }
        }
        let fail = |states: &mut BTreeMap<String, RepositoryDefinitionState>| {
            *states.get_mut(repository).expect("visiting repository") =
                RepositoryDefinitionState::Unavailable;
            false
        };
        let label = repository_definition_label(repository);
        if occupied.contains(label.as_str()) || self.ids.contains_key(&label) {
            return fail(states);
        }
        let candidate = self.ids.get(repository).and_then(|id| {
            let node = self.slots[*id].rule.as_ref()?;
            let inputs = if let Some(inputs) = self.ordinary_inputs.get(id) {
                inputs.clone()
            } else {
                match node.prepared.repository_inputs.as_ref()? {
                    RepositoryInputs::DefinitionOnly | RepositoryInputs::WithSiblings(_) => {
                        Vec::new()
                    }
                }
            };
            Some((node.prepared.definition_digest, inputs))
        });
        let Some(candidate) = candidate else {
            return fail(states);
        };
        let (definition_digest, inputs) = candidate;
        for input in inputs.iter().filter(|input| is_repository_node(input)) {
            if !self.plan_repository_definition(input, occupied, states) {
                return fail(states);
            }
        }
        *states.get_mut(repository).expect("visiting repository") =
            RepositoryDefinitionState::Complete {
                label,
                definition_digest,
                inputs,
            };
        true
    }

    fn prepare_inputs(
        &mut self,
        fine: &BTreeSet<String>,
        mapping: &HashMap<String, String>,
        views: &RepositoryViews<'_>,
        declarations: &BTreeMap<String, Arc<BTreeSet<String>>>,
    ) {
        let empty = HashMap::new();
        let canonical_fine = fine.iter().any(|repo| repo.starts_with("@@"));
        // A rule sees the translation only when it needs it, so there is one index per map.
        let fine_translated = &FineGrainedRepos::new(fine, mapping);
        let fine_untranslated = &FineGrainedRepos::new(fine, &empty);
        let work: Vec<_> = self
            .slots
            .iter_mut()
            .enumerate()
            .filter_map(|(index, slot)| {
                let node = Rc::get_mut(slot.rule.as_mut()?)?;
                Some((
                    index,
                    std::mem::take(&mut node.rule.rule_input),
                    declarations.get(&node.rule.name),
                ))
            })
            .collect();
        let ids = &self.ids;
        let prepared = hash_pool().install(|| {
            work.into_par_iter()
                .map(|(index, mut inputs, declarations)| {
                    let (fine, canonical) = if needs_repo_nodes(&inputs, canonical_fine) {
                        (fine_translated, mapping)
                    } else {
                        (fine_untranslated, &empty)
                    };
                    for i in 0..inputs.len() {
                        if let Some(definition) = views
                            .get(&index)
                            .and_then(|operands| operands.get(inputs[i].as_str()))
                        {
                            inputs.push(definition.to_string());
                            continue;
                        }
                        if let Cow::Owned(synthetic) =
                            transform_external_input(&inputs[i], fine, canonical)
                        {
                            inputs.push(synthetic);
                        }
                    }
                    // These are returned definitions of the actual candidate declarations.
                    // An unrelated BUILD edit elsewhere in their repository cannot change
                    // eligibility. Authored inputs above retain their usual repository coverage.
                    inputs.extend(
                        declarations
                            .into_iter()
                            .flat_map(|group| group.iter().cloned()),
                    );
                    inputs.sort_unstable();
                    inputs.dedup();
                    let positions = inputs
                        .iter()
                        .map(|key| {
                            ids.get(target_label(key))
                                .and_then(|id| NonZeroUsize::new(id + 1))
                        })
                        .collect::<Box<[_]>>();
                    (index, inputs, positions)
                })
                .collect::<Vec<_>>()
        });
        for (index, inputs, positions) in prepared {
            let node = self.slots[index]
                .rule
                .as_mut()
                .and_then(Rc::get_mut)
                .expect("unique input owner");
            node.rule.rule_input = inputs;
            node.input_positions = Some(positions);
        }
    }

    fn slot(&mut self, name: String) -> &mut LabelSlot {
        let id = self.ids.entry(name).or_insert_with(|| {
            self.slots.push(LabelSlot::default());
            self.slots.len() - 1
        });
        &mut self.slots[*id]
    }

    fn get(&self, name: &str) -> Option<&LabelSlot> {
        self.ids.get(name).map(|&id| &self.slots[id])
    }

    fn get_mut(&mut self, name: &str) -> Option<&mut LabelSlot> {
        self.ids.get(name).map(|&id| &mut self.slots[id])
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &LabelSlot)> {
        self.ids.iter().map(|(name, &id)| (name, &self.slots[id]))
    }
}

#[derive(Default)]
struct LabelSlot {
    rule: Option<Rc<RuleNode>>,
    source: Option<NonZeroUsize>,
    replaced_canonical: Option<Rc<RuleNode>>,
}

impl LabelSlot {
    fn completed(&self, key: &str) -> Option<&TargetDigest> {
        self.replaced_canonical
            .as_ref()
            .or_else(|| self.rule.as_ref().filter(|node| node.rule.name == key))?
            .digest
            .get()
    }
    fn resolving<'a>(&self, key: Cow<'a, str>) -> Option<Input<'a>> {
        let prior = self
            .replaced_canonical
            .as_ref()
            .and_then(|node| node.digest.get())
            .map(|digest| digest.overall);
        Some(Input::Rule(key, self.rule.clone()?, prior))
    }
    fn source(&self, digests: &[DigestBytes]) -> Option<DigestBytes> {
        self.source.map(|i| digests[i.get() - 1])
    }

    fn set_source(&mut self, digests: &mut Vec<DigestBytes>, digest: DigestBytes) {
        if let Some(i) = self.source {
            digests[i.get() - 1] = digest;
        } else {
            digests.push(digest);
            self.source = NonZeroUsize::new(digests.len());
        }
    }
}

enum Input<'a> {
    Source(DigestBytes),
    Rule(Cow<'a, str>, Rc<RuleNode>, Option<DigestBytes>),
}

struct HashContext<'a> {
    options: &'a HashOptions,
    source_hasher: &'a SourceHasher<'a>,
    verification: Option<VerificationState<'a>>,
    source_digests: Vec<DigestBytes>,
    rules: Labels,
    /// Keys in `rules` grouped by label, sorted, for configured keys only: the fallback when
    /// an input names a configured instance that is not in `rules`. Built on the first miss,
    /// since most graphs never need it, and never for a plain query, where every key is a
    /// bare label and resolves directly.
    label_instances: Option<HashMap<String, Vec<String>>>,
    repository_input_digests: HashMap<String, (Vec<u8>, Sha256)>,
    seed_hash: DigestBytes,
    package_bzl_seeds: BTreeMap<String, DigestBytes>,
    bzl_digests: HashMap<String, Option<(String, DigestBytes)>>,
    always_affected_seed: DigestBytes,
    components: Components<Rc<RuleNode>, (TargetDigest, Option<RuleRecipe>)>,
    /// Partial-graph mode: collects every rule's recipe as it is hashed.
    recorder: Option<RecipeRecorder>,
    /// The fine-grained index for rules hashed without and with the canonical translation.
    fine_grained_inputs: [OnceCell<FineGrainedRepos>; 2],
}

impl HashContext<'_> {
    fn apply_repository_inputs(
        &mut self,
        inputs: &RepositoryInputGroup,
        builder: &mut TargetDigestBuilder,
    ) -> bool {
        use std::collections::hash_map::Entry;
        let (labels, transitive) = match self
            .repository_input_digests
            .entry(inputs.extension.clone())
        {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mut labels = Vec::new();
                let mut transitive = Sha256::new();
                for label in &inputs.labels {
                    // An unfinished rule may enter a cycle; let the normal traversal decide
                    // its digest. A source contributes to the owner's direct hash instead.
                    let Some(digest) = self
                        .rules
                        .get(label)
                        .filter(|slot| slot.source.is_none())
                        .and_then(|slot| slot.completed(label))
                    else {
                        return false;
                    };
                    labels.extend_from_slice(label.as_bytes());
                    transitive.update(digest.overall);
                }
                entry.insert((labels, transitive))
            }
        };
        // Each hub has its own direct prefix. Its ordered child digests form the
        // entire transitive prefix; visibility edges, if present, are appended later.
        builder.direct(labels);
        builder.overall = transitive.clone();
        if builder.track_deps {
            builder.deps.clone_from(&inputs.labels);
        }
        if let Some(recipe) = &mut builder.recipe {
            // Hub members are rule keys already hashed under their own names.
            recipe.deps.clone_from(&inputs.labels);
        }
        true
    }

    /// Digests one rule, named by its key: its label, or under cquery its configured identity
    /// `label|checksum` (see [`crate::bazel::CONFIGURED_SEPARATOR`]). Two configured instances
    /// of one label are two nodes here, each with its own inputs, so an edge from one instance
    /// to the other is a dependency and not a cycle.
    fn rule_digest(&mut self, key: &str, path: &mut Vec<Rc<RuleNode>>) -> Result<TargetDigest> {
        let slot = self
            .rules
            .get(key)
            .ok_or_else(|| anyhow!("Unable to find rule {key}"))?;
        if let Some(digest) = slot
            .replaced_canonical
            .as_ref()
            .and_then(|node| node.digest.get())
        {
            return Ok(digest.clone());
        }
        let rule = slot
            .rule
            .clone()
            .ok_or_else(|| anyhow!("Unable to find rule {key}"))?;
        match self.node_digest(&rule, path)? {
            Visit::Complete(digest) => Ok(digest),
            Visit::Pending(_) => unreachable!("a top-level rule completes its component"),
        }
    }

    fn node_digest(
        &mut self,
        rule: &Rc<RuleNode>,
        path: &mut Vec<Rc<RuleNode>>,
    ) -> Result<Visit<TargetDigest>> {
        if let Some(digest) = rule.digest.get() {
            return Ok(Visit::Complete(digest.clone()));
        }
        let canonical_key = &rule.rule.name;
        if let Some(position) = rule.component.get() {
            return Ok(Visit::Pending(position.get() - 1));
        }
        let component_position = self.components.enter(Rc::clone(rule));
        rule.component
            .set(NonZeroUsize::new(component_position + 1));
        path.push(Rc::clone(rule));

        let mut builder =
            TargetDigestBuilder::new(self.options.track_deps, self.recorder.is_some());
        if let Some(context) = self
            .verification
            .as_ref()
            .and_then(|state| state.coverage.rule_context(canonical_key))
        {
            builder.start_verification(context);
        }
        builder.direct(rule.prepared.definition_digest);
        builder.direct(self.seed_hash);
        if let Some(seed) = self.rule_bzl_seed(&rule.rule)? {
            builder.direct(seed);
        } else if let Some(seed) = self
            .package_bzl_seeds
            .get(label_package(target_label(&rule.rule.name)))
        {
            builder.direct(seed);
        }
        if !self.options.always_affected_tags.is_empty()
            && rule_tags(&rule.rule)
                .iter()
                .any(|tag| self.options.always_affected_tags.contains(*tag))
        {
            builder.direct(self.always_affected_seed);
        }

        let mut inputs: Vec<Cow<'_, str>> = if rule.input_positions.is_some() {
            rule.rule
                .rule_input
                .iter()
                .map(|name| Cow::Borrowed(name.as_str()))
                .collect()
        } else {
            // cquery prints canonical labels (`@@rules_rs++crate+bd_crates//:anyhow`), while the
            // synthetic `//external:<repo>` nodes are named by the root's apparent names. Only fetch
            // the translation when a rule actually names a canonical repository, or a fine-grained
            // repository is given by its canonical name and has to be recognized under the apparent
            // name `query` prints, so a plain `query` or WORKSPACE run never pays for the extra
            // `bazel mod` call.
            let empty_repo_nodes = HashMap::new();
            let fine = &self.options.bazel.fine_grained_external_repos;
            let translated = needs_repo_nodes(
                &rule.rule.rule_input,
                fine.iter().any(|repo| repo.starts_with("@@")),
            );
            let canonical_repo_nodes = if translated {
                self.source_hasher.external_resolver.canonical_repo_nodes()
            } else {
                &empty_repo_nodes
            };
            rule_inputs(
                &rule.rule,
                self.options.bazel.use_cquery,
                self.fine_grained_inputs[usize::from(translated)]
                    .get_or_init(|| FineGrainedRepos::new(fine, canonical_repo_nodes)),
                canonical_repo_nodes,
            )
        };
        if let Some(group) = rule
            .prepared
            .repository_inputs
            .as_ref()
            .and_then(RepositoryInputs::siblings)
        {
            if !self.apply_repository_inputs(group, &mut builder) {
                inputs.extend(
                    group
                        .labels
                        .iter()
                        .map(|input| Cow::Borrowed(input.as_str())),
                );
            }
        }
        for (position, encoded_input) in inputs.into_iter().enumerate() {
            let input_slot = rule
                .input_positions
                .as_ref()
                .and_then(|ids| ids.get(position).copied().flatten());
            builder.direct(encoded_input.as_bytes());
            let input_label = target_label(&encoded_input);
            let verify_input = builder.verification.is_some()
                && self
                    .verification
                    .as_ref()
                    .is_some_and(|state| state.coverage.requires(canonical_key, &encoded_input));
            match self.resolve_input(&encoded_input, input_label, input_slot, path) {
                Some(Input::Source(digest)) => {
                    builder.source(input_label, digest);
                    if verify_input {
                        let context = (encoded_input == input_label)
                            .then(|| {
                                self.verification
                                    .as_ref()
                                    .and_then(|state| state.coverage.source_context(input_label))
                            })
                            .flatten();
                        builder.verification_input(&encoded_input, context);
                    }
                }
                Some(Input::Rule(dependency, node, prior))
                    if dependency.as_ref() != canonical_key =>
                {
                    let cached = node.digest.get();
                    let cached_verified = if verify_input && prior.is_none() && cached.is_some() {
                        self.verification
                            .as_ref()
                            .and_then(|state| state.contexts.get(&node.rule.name).copied())
                    } else {
                        None
                    };
                    let (digest, verified) =
                        match prior.or_else(|| cached.map(|digest| digest.overall)) {
                            Some(digest) => (Some(digest), cached_verified),
                            None => match self.node_digest(&node, path)? {
                                Visit::Complete(digest) => {
                                    let verified = self.verification.as_ref().and_then(|state| {
                                        state.contexts.get(&node.rule.name).copied()
                                    });
                                    (Some(digest.overall), verified)
                                }
                                Visit::Pending(dependency) => {
                                    self.components.reaches(component_position, dependency);
                                    (None, None)
                                }
                            },
                        };
                    match digest {
                        Some(digest) => {
                            builder.transitive(&dependency, || node.rule.name.clone(), digest);
                        }
                        None => builder.dependency(&dependency, || node.rule.name.clone()),
                    }
                    if verify_input {
                        let context = self.verification.as_ref().and_then(|state| {
                            state.coverage.resolved_context(
                                &encoded_input,
                                &dependency,
                                &node.rule.name,
                                verified,
                            )
                        });
                        builder.verification_input(&encoded_input, context);
                    }
                }
                _ => {
                    if verify_input {
                        builder.verification_input(&encoded_input, None);
                    }
                    if let Some(digest) = self.source_hasher.soft_digest(input_label, &[])? {
                        self.rules
                            .slot(input_label.to_owned())
                            .set_source(&mut self.source_digests, digest);
                        builder.source(input_label, digest);
                    } else if self.options.bazel.verbose {
                        eprintln!(
                            "[Warn] Unable to calculate digest for input {input_label} for rule {}",
                            rule.rule.name
                        );
                    }
                }
            }
        }

        if !self.options.ignored_attributes.contains("visibility") {
            for package_group in visibility_package_groups(&rule.rule) {
                if package_group == target_label(canonical_key) {
                    continue;
                }
                let Some(group_slot) = self.rules.get(package_group) else {
                    continue;
                };
                let Some(group) = group_slot.rule.as_ref() else {
                    continue;
                };
                if group.rule.rule_class != "package_group" {
                    continue;
                }
                builder.direct(package_group.as_bytes());
                let digest = match group_slot
                    .completed(package_group)
                    .or_else(|| group.digest.get())
                {
                    Some(digest) => Some(digest.overall),
                    None => match self.node_digest(&Rc::clone(group), path)? {
                        Visit::Complete(digest) => Some(digest.overall),
                        Visit::Pending(dependency) => {
                            self.components.reaches(component_position, dependency);
                            None
                        }
                    },
                };
                match digest {
                    Some(digest) => {
                        builder.transitive(package_group, || package_group.to_owned(), digest);
                    }
                    None => builder.dependency(package_group, || package_group.to_owned()),
                }
            }
        }

        path.pop().expect("rule path contains the current rule");
        // Publish a context only when the normal node completes. A required edge to an
        // unfinished component has already made its parent unverified.
        if let Some(verified) = builder.finish_verification() {
            self.verification
                .as_mut()
                .expect("verification context has a capture")
                .pending
                .insert(canonical_key.clone(), verified);
        }
        match self.components.finish(component_position, builder.finish()) {
            Completion::Pending(lowlink) => Ok(Visit::Pending(lowlink)),
            Completion::Single(node, (digest, recipe)) => {
                self.complete_rule(&node, &digest, recipe);
                Ok(Visit::Complete(digest))
            }
            Completion::Cycle(members) => {
                let component = component_digest(
                    members
                        .iter()
                        .map(|(node, (digest, _))| (node.rule.name.as_str(), digest.overall)),
                );
                let count = members.len();
                let representative = members
                    .iter()
                    .map(|(node, _)| node.rule.name.as_str())
                    .min()
                    .expect("a cycle has members")
                    .to_owned();
                for (node, (mut digest, recipe)) in members {
                    digest.overall = member_digest(component, &node.rule.name, digest.overall);
                    self.complete_rule(&node, &digest, recipe);
                }
                eprintln!(
                    "[Warn] Circular dependency detected among {count} rules including {representative}; hashing their contributions together"
                );
                Ok(Visit::Complete(
                    rule.digest
                        .get()
                        .expect("the component root is complete")
                        .clone(),
                ))
            }
        }
    }

    fn complete_rule(
        &mut self,
        rule: &Rc<RuleNode>,
        digest: &TargetDigest,
        recipe: Option<RuleRecipe>,
    ) {
        if let Some(state) = &mut self.verification {
            if let Some((key, verified)) = state.pending.remove_entry(&rule.rule.name) {
                state.contexts.insert(key, verified);
            }
        }
        if let (Some(recorder), Some(recipe)) = (&mut self.recorder, recipe) {
            recorder.record_rule(&rule.rule.name, recipe);
        }
        rule.digest
            .set(digest.clone())
            .expect("a completed rule is returned from its node");
        rule.component.set(None);
    }

    /// The key of the rule a rule input resolves to.
    ///
    /// A configured input names the exact instance it points at; that instance is used when
    /// it was hashed, and a bare label (every input of a plain query) resolves directly.
    /// Otherwise the edge falls back to a configured instance of the same label, which keeps
    /// edges to instances outside the query result resolving as they always have. The
    /// fallback never closes a cycle through the path being hashed: a configured graph Bazel
    /// analyzed has none, so such an edge points at an instance that is simply not in the
    /// result, and is dropped.
    fn resolve_input<'a>(
        &mut self,
        encoded_input: &'a str,
        input_label: &'a str,
        input_slot: Option<NonZeroUsize>,
        path: &[Rc<RuleNode>],
    ) -> Option<Input<'a>> {
        let bare = input_slot
            .map(|id| &self.rules.slots[id.get() - 1])
            .or_else(|| self.rules.get(input_label));
        if let Some(digest) = bare.and_then(|slot| slot.source(&self.source_digests)) {
            return Some(Input::Source(digest));
        }
        if encoded_input != input_label {
            if let Some(resolved) = self
                .rules
                .get(encoded_input)
                .and_then(|slot| slot.resolving(Cow::Borrowed(encoded_input)))
            {
                return Some(resolved);
            }
        }
        if let Some(resolved) = bare.and_then(|slot| slot.resolving(Cow::Borrowed(input_label))) {
            return Some(resolved);
        }
        let rules = &self.rules;
        let fallback = self
            .label_instances
            .get_or_insert_with(|| {
                configured_label_instances(
                    rules
                        .iter()
                        .filter_map(|(key, slot)| slot.rule.as_ref().map(|_| key)),
                )
            })
            .get(input_label)?
            .first()?;
        if path.iter().any(|entry| entry.rule.name == *fallback) {
            return None;
        }
        rules
            .get(fallback)
            .and_then(|slot| slot.resolving(Cow::Owned(fallback.clone())))
    }

    fn rule_bzl_seed(&mut self, rule: &Rule) -> Result<Option<DigestBytes>> {
        if rule.instantiation_stack.is_empty() {
            return Ok(None);
        }
        let paths = rule
            .instantiation_stack
            .iter()
            .map(|frame| starlark_stack_path(frame))
            .filter(|path| path.ends_with(".bzl") || path.ends_with(".scl"))
            .collect::<BTreeSet<_>>();
        let mut sources = BTreeMap::new();
        for path in paths {
            let source = match self.bzl_digests.entry(path.to_owned()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(self.source_hasher.stack_source(path)?),
            };
            if let Some((label, digest)) = source {
                sources.insert(label.clone(), *digest);
            }
        }
        let mut hasher = Sha256::new();
        for (label, digest) in sources {
            hasher.update(label.as_bytes());
            hasher.update(digest);
        }
        Ok(Some(hasher.finalize().into()))
    }
}

struct RuleNode {
    rule: Rule,
    prepared: PreparedRule,
    digest: OnceCell<TargetDigest>,
    /// One-based position in the unfinished component stack.
    component: Cell<Option<NonZeroUsize>>,
    input_positions: Option<Box<[Option<NonZeroUsize>]>>,
}

impl RuleNode {
    fn new(rule: Rule, prepared: PreparedRule) -> Self {
        Self {
            rule,
            prepared,
            digest: OnceCell::new(),
            component: Cell::new(None),
            input_positions: None,
        }
    }
}

struct PreparedRule {
    definition_digest: DigestBytes,
    repository_inputs: Option<RepositoryInputs>,
    /// Partial-graph mode: the workspace paths a repository rule's definition digest folds in
    /// (see [`partial::rule_loading_inputs`]); empty for every other rule.
    loading_inputs: Vec<String>,
}

/// The loading inputs of a repository rule, in partial-graph mode only.
fn partial_loading_inputs(options: &HashOptions, rule: &Rule) -> Vec<String> {
    if options.partial_tree.is_none() {
        return Vec::new();
    }
    partial::rule_loading_inputs(rule, &options.bazel.workspace)
}

fn source_seed(source: &SourceTarget) -> DigestBytes {
    let mut hasher = Sha256::new();
    hasher.update(source.name.as_bytes());
    for subinclude in &source.subincludes {
        hasher.update(subinclude.as_bytes());
    }
    hasher.finalize().into()
}

/// A stack location can omit its column and line; paths can contain colons.
fn starlark_stack_path(frame: &str) -> &str {
    let mut path = frame.rsplit_once(": ").map_or(frame, |(path, _)| path);
    for _ in 0..2 {
        let Some((prefix, suffix)) = path.rsplit_once(':') else {
            break;
        };
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            break;
        }
        path = prefix;
    }
    path
}

fn hash_seed_files(workspace: &Path, paths: &BTreeSet<PathBuf>) -> Result<DigestBytes> {
    let mut hasher = Sha256::new();
    for path in paths {
        let absolute = if path.is_absolute() {
            path.clone()
        } else {
            workspace.join(path)
        };
        hash_file_into(&mut hasher, &absolute)
            .with_context(|| format!("failed to read seed file {}", absolute.display()))?;
    }
    Ok(hasher.finalize().into())
}

fn hash_file_into(hasher: &mut Sha256, path: &Path) -> Result<File> {
    // One read buffer per thread, zeroed once. A fresh `[0; FILE_HASH_BUFFER_SIZE]` per call
    // zeroed 64 KiB for every hashed file, and most source files are far smaller than that.
    thread_local! {
        static BUFFER: RefCell<Box<[u8]>> =
            RefCell::new(vec![0; FILE_HASH_BUFFER_SIZE].into_boxed_slice());
    }
    let mut file = File::open(path)?;
    BUFFER.with(|buffer| -> Result<()> {
        let mut buffer = buffer.borrow_mut();
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                return Ok(());
            }
            hasher.update(&buffer[..read]);
        }
    })?;
    Ok(file)
}

/// Hashes a directory tree deterministically: every entry's workspace-independent relative path
/// and kind, plus regular-file contents and executable bits and symlink targets. Entries are
/// visited in sorted order so the digest does not depend on readdir order.
pub(crate) fn hash_directory_into(hasher: &mut Sha256, root: &Path) -> Result<()> {
    hash_directory_tree(hasher, root, false)
}

// Only the non-Unix branch can fail; the Unix one hashes the raw bytes.
#[allow(clippy::unnecessary_wraps)]
fn hash_directory_entry_path(hasher: &mut Sha256, path: &Path, strict: bool) -> Result<()> {
    for (index, component) in path.components().enumerate() {
        if index != 0 {
            hasher.update(b"/");
        }
        let name = component.as_os_str();
        if strict {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                hasher.update(name.as_bytes());
            }
            #[cfg(not(unix))]
            hasher.update(
                name.to_str()
                    .with_context(|| {
                        format!("cannot fingerprint non-UTF-8 directory entry {path:?}")
                    })?
                    .as_bytes(),
            );
        } else {
            hasher.update(name.to_string_lossy().as_bytes());
        }
    }
    Ok(())
}

fn hash_directory_tree(hasher: &mut Sha256, root: &Path, strict: bool) -> Result<()> {
    for entry in walkdir::WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry?;
        hash_directory_entry_path(hasher, entry.path().strip_prefix(root)?, strict)?;
        hasher.update([0]);
        let file_type = entry.file_type();
        if strict && !file_type.is_symlink() {
            hash_permissions(hasher, &entry.metadata()?);
        }
        if file_type.is_symlink() {
            if strict {
                bail!(
                    "cannot fingerprint symlink inside repository input directory {}",
                    entry.path().display()
                );
            }
            let target = fs::read_link(entry.path())?;
            hasher.update(b"symlink");
            hasher.update(target.to_string_lossy().as_bytes());
        } else if file_type.is_dir() {
            hasher.update(b"dir");
        } else if file_type.is_file() {
            let mut content = Sha256::new();
            hash_file_into(&mut content, entry.path())?;
            hasher.update(b"file");
            hasher.update(content.finalize());
            hasher.update([u8::from(owner_executable(entry.path()))]);
        } else if strict {
            bail!(
                "unsupported entry in repository input directory {}",
                entry.path().display()
            );
        } else {
            hasher.update(b"other");
        }
        hasher.update([0]);
    }
    Ok(())
}

/// Resolve only complete canonical labels. Both ordinary archive overlays and
/// isolated repository inputs use the physical path denoted by the label.
pub(crate) fn repository_input_path(label: &str) -> Result<(&str, PathBuf)> {
    let (repo, target) = label
        .strip_prefix("@@")
        .and_then(|s| s.split_once("//"))
        .with_context(|| format!("invalid repository input {label}"))?;
    let (package, name) = target
        .split_once(':')
        .with_context(|| format!("incomplete repository input {label}"))?;
    if repo.contains(['/', '\\'])
        || matches!(repo, "." | "..")
        || name.is_empty()
        || name.contains(':')
        || [package, name]
            .iter()
            .filter(|value| !value.is_empty())
            .any(|value| {
                value.contains('\\') || value.split('/').any(|part| matches!(part, "" | "." | ".."))
            })
    {
        bail!("invalid repository input path {label}");
    }
    Ok((repo, external_label_path(target)))
}

/// Repository rules address the label's physical path, even when query calls it an alias.
fn repository_input_digest(
    workspace: &Path,
    output_base: &Path,
    label: &str,
) -> Result<DigestBytes> {
    let (repo, relative) = repository_input_path(label)?;
    let root = if repo.is_empty() {
        workspace.to_owned()
    } else {
        output_base.join("external").join(repo)
    };
    let metadata = fs::metadata(&root).with_context(|| {
        format!(
            "repository for {label} is not materialized at {}",
            root.display()
        )
    })?;
    if !metadata.is_dir() {
        bail!(
            "repository for {label} is not a directory: {}",
            root.display()
        );
    }
    let path = root.join(relative);
    let mut digest = Sha256::new();
    match fs::metadata(&path) {
        Ok(metadata) => {
            hash_permissions(&mut digest, &metadata);
            if metadata.is_file() {
                digest.update(b"file");
                hash_file_into(&mut digest, &path).with_context(|| {
                    format!("reading repository input {label} at {}", path.display())
                })?;
            } else if metadata.is_dir() {
                digest.update(b"directory");
                hash_directory_tree(&mut digest, &path, true)?;
            } else {
                bail!("unsupported repository input {label} at {}", path.display());
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            digest.update(b"absent");
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("inspecting repository input {label} at {}", path.display())
            });
        }
    }
    Ok(digest.finalize().into())
}

fn hash_permissions(digest: &mut Sha256, metadata: &fs::Metadata) {
    // Preserve the existing encoding of ordinary 0644 files and 0755 executables/directories.
    // The checkout's umask is not part of a Bazel source artifact.
    #[cfg(unix)]
    {
        let mode: u32 = if metadata.is_dir() || metadata_owner_executable(metadata) {
            0o755
        } else {
            0o644
        };
        digest.update(mode.to_le_bytes());
    }
    #[cfg(not(unix))]
    digest.update([u8::from(metadata.permissions().readonly())]);
}

fn external_label_path(target: &str) -> PathBuf {
    PathBuf::from(target.trim_start_matches(':').replace(':', "/"))
}

fn unique_invocation_seed() -> DigestBytes {
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_le_bytes(),
    );
    hasher.finalize().into()
}

fn package_bzl_seeds(
    targets: &[Target],
    source_hasher: &SourceHasher<'_>,
) -> Result<BTreeMap<String, DigestBytes>> {
    let mut packages = BTreeMap::<String, BTreeSet<String>>::new();
    for target in targets {
        let Some(source) = target.source_file.as_option() else {
            continue;
        };
        if source.subinclude.is_empty() {
            continue;
        }
        packages
            .entry(label_package(&source.name).to_owned())
            .or_default()
            .extend(source.subinclude.iter().cloned());
    }
    let mut result = BTreeMap::new();
    for (package, labels) in packages {
        let mut hasher = Sha256::new();
        let mut tracked = false;
        for label in labels {
            if let Some(digest) = source_hasher.soft_digest(&label, &[])? {
                tracked = true;
                hasher.update(label.as_bytes());
                hasher.update(digest);
            }
        }
        if tracked {
            result.insert(package, hasher.finalize().into());
        }
    }
    Ok(result)
}

struct Sha256Sink<'a>(&'a mut Sha256);

impl EncodeSink for Sha256Sink<'_> {
    fn put_u8(&mut self, value: u8) {
        self.0.update([value]);
    }

    fn put_slice(&mut self, src: &[u8]) {
        self.0.update(src);
    }

    fn put_u32_le(&mut self, value: u32) {
        self.0.update(value.to_le_bytes());
    }

    fn put_u64_le(&mut self, value: u64) {
        self.0.update(value.to_le_bytes());
    }
}

/// Repository rules (`//external:*`) that pin their download with `sha256` or `integrity` fetch
/// byte-identical content from any URL, so a mirror or registry move must not impact every
/// target that depends on the repository. Only such rules get their `url`/`urls` skipped.
fn pins_download_content(rule: &Rule) -> bool {
    rule.name.starts_with("//external:")
        && rule.attribute.iter().any(|attribute| {
            matches!(attribute.name.as_str(), "sha256" | "integrity")
                && attribute
                    .string_value
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
        })
}

/// Registry patches, overlay files and the module's `MODULE.bazel` each carry their own integrity
/// (the `remote_patches` values, `remote_file_integrity`, `remote_module_file_integrity`), so,
/// like a pinned `url`/`urls`, their URLs cannot change what is fetched. A
/// `file://%workspace%/...` registry expands to the checkout's absolute path, so hashing these
/// URLs would give identical checkouts at different paths different hashes. Returns a copy of
/// `attribute` without the URLs that an integrity in `repository_attributes` pins, or `None` when
/// `attribute` is none of `remote_patches`, `remote_file_urls` and `remote_module_file_urls`.
pub(crate) fn without_integrity_pinned_urls(
    attribute: &crate::proto::blaze_query::Attribute,
    repository_attributes: &[crate::proto::blaze_query::Attribute],
) -> Option<crate::proto::blaze_query::Attribute> {
    if !matches!(
        attribute.name.as_str(),
        "remote_patches" | "remote_file_urls" | "remote_module_file_urls"
    ) {
        return None;
    }
    let mut stripped = attribute.clone();
    match attribute.name.as_str() {
        "remote_patches" => {
            // Entries keep their order, which is the order the patches apply in.
            for entry in &mut stripped.string_dict_value {
                if !entry.value.is_empty() {
                    entry.key.clear();
                }
            }
        }
        "remote_module_file_urls" => {
            let pinned = repository_attributes.iter().any(|other| {
                other.name == "remote_module_file_integrity"
                    && other
                        .string_value
                        .as_deref()
                        .is_some_and(|value| !value.is_empty())
            });
            if pinned {
                stripped.string_list_value.clear();
            }
        }
        "remote_file_urls" => {
            let pinned = repository_attributes
                .iter()
                .filter(|other| other.name == "remote_file_integrity")
                .flat_map(|other| &other.string_dict_value)
                .filter(|entry| !entry.value.is_empty())
                .map(|entry| entry.key.as_str())
                .collect::<HashSet<_>>();
            for entry in &mut stripped.string_list_dict_value {
                if pinned.contains(entry.key.as_str()) {
                    entry.value.clear();
                }
            }
        }
        _ => return None,
    }
    Some(stripped)
}

/// Bazel emits this STRING attribute for its synthetic rule hash, which includes
/// selector mappings omitted from a filtered attribute list. Its value is opaque
/// and is already part of the caller's ordinary definition digest.
pub(crate) fn projected_filegroup_definition(rule: &Rule) -> Option<DigestBytes> {
    let mut attributes = rule
        .attribute
        .iter()
        .filter(|attr| attr.name == "$internal_attr_hash");
    let hash = attributes.next()?;
    (attributes.next().is_none()
        && hash.r#type == AttributeKind::String
        && hash
            .string_value
            .as_ref()
            .is_some_and(|value| !value.is_empty()))
    .then(|| rule_definition_digest(rule, &HashSet::new()))
}

impl FilegroupWitness {
    fn matches_definition(&self, actual: DigestBytes, ignored: &HashSet<String>) -> bool {
        let Self {
            declaration,
            projected_definition,
        } = self;
        *projected_definition == Some(actual)
            || rule_definition_digest(declaration, ignored) == actual
    }
}

fn rule_definition_digest(rule: &Rule, ignored: &HashSet<String>) -> DigestBytes {
    rule_definition_digest_encoded(rule, &[], ignored)
}

/// One of a rule's attributes as the definition digest covers it: its message encoding.
enum HashedAttribute<'r, 'e> {
    Decoded(&'r crate::proto::blaze_query::Attribute),
    Encoded(&'e EncodedAttribute<'e>),
}

impl HashedAttribute<'_, '_> {
    fn name(&self) -> &str {
        match self {
            Self::Decoded(attribute) => &attribute.name,
            Self::Encoded(attribute) => attribute.name,
        }
    }
}

/// [`rule_definition_digest`] of the rule that `rule` and `encoded` together describe: `rule`
/// holds the attributes that were decoded and `encoded` the ones left encoded, each at its
/// position among all of the rule's attributes (see [`crate::bazel::EncodedAttribute`]). An
/// encoded attribute hashes Bazel's bytes, which are the bytes re-encoding the decoded attribute
/// produces, so the digest does not depend on which attributes were decoded.
fn rule_definition_digest_encoded(
    rule: &Rule,
    encoded: &[EncodedAttribute<'_>],
    ignored: &HashSet<String>,
) -> DigestBytes {
    if encoded.is_empty() {
        return rule_definition_digest_decoded(rule, ignored);
    }
    // Encoded attributes only come from rules outside `//external`, so URL skipping and
    // integrity-pinned stripping (repository rules only) never apply here.
    debug_assert!(!rule.name.starts_with("//external:"));
    let mut hasher = Sha256::new();
    hasher.update(rule.rule_class.as_bytes());
    hasher.update(target_label(&rule.name).as_bytes());
    if let Some(environment_hash) = &rule.skylark_environment_hash_code {
        hasher.update(environment_hash.as_bytes());
    }
    let total = rule.attribute.len() + encoded.len();
    let mut attributes = Vec::with_capacity(total);
    let mut decoded = rule.attribute.iter();
    let mut pending = encoded.iter().peekable();
    for position in 0..total {
        match pending.next_if(|attribute| attribute.position == position) {
            Some(attribute) => attributes.push(HashedAttribute::Encoded(attribute)),
            None => attributes.extend(decoded.next().map(HashedAttribute::Decoded)),
        }
    }
    // Stable, like the decoded path: equal names keep query order.
    if !attributes
        .windows(2)
        .all(|pair| pair[0].name() <= pair[1].name())
    {
        attributes.sort_by(|left, right| left.name().cmp(right.name()));
    }
    let mut size_cache = SizeCache::new();
    for attribute in attributes {
        match attribute {
            HashedAttribute::Decoded(attribute) => hash_attribute(
                attribute,
                ignored,
                false,
                None,
                &mut size_cache,
                &mut hasher,
            ),
            HashedAttribute::Encoded(attribute) => {
                if attribute.name != "generator_location" && !ignored.contains(attribute.name) {
                    hasher.update(attribute.bytes);
                }
            }
        }
    }
    hasher.finalize().into()
}

fn rule_definition_digest_decoded(rule: &Rule, ignored: &HashSet<String>) -> DigestBytes {
    let mut hasher = Sha256::new();
    hasher.update(rule.rule_class.as_bytes());
    hasher.update(target_label(&rule.name).as_bytes());
    if let Some(environment_hash) = &rule.skylark_environment_hash_code {
        hasher.update(environment_hash.as_bytes());
    }
    let skip_urls = pins_download_content(rule);
    let repository_attributes = rule
        .name
        .starts_with("//external:")
        .then_some(rule.attribute.as_slice());
    let mut size_cache = SizeCache::new();
    let attributes_are_sorted = rule
        .attribute
        .windows(2)
        .all(|pair| pair[0].name <= pair[1].name);
    if attributes_are_sorted {
        for attribute in &rule.attribute {
            hash_attribute(
                attribute,
                ignored,
                skip_urls,
                repository_attributes,
                &mut size_cache,
                &mut hasher,
            );
        }
    } else {
        let mut attributes = rule.attribute.iter().collect::<Vec<_>>();
        attributes.sort_by_key(|attribute| &attribute.name);
        for attribute in attributes {
            hash_attribute(
                attribute,
                ignored,
                skip_urls,
                repository_attributes,
                &mut size_cache,
                &mut hasher,
            );
        }
    }
    hasher.finalize().into()
}

#[cfg(test)]
fn prehash_rule(rule: &mut Rule, ignored: &HashSet<String>) -> DigestBytes {
    prehash_encoded_rule(rule, &[], ignored)
}

/// [`prehash_rule`] for a rule some of whose attributes were left encoded by the query decoder.
fn prehash_encoded_rule(
    rule: &mut Rule,
    encoded: &[EncodedAttribute<'_>],
    ignored: &HashSet<String>,
) -> DigestBytes {
    let digest = rule_definition_digest_encoded(rule, encoded, ignored);
    rule.attribute
        .retain(|attribute| attribute.name == "tags" || attribute.name == "visibility");
    // `retain` keeps the buffer it was decoded into. An `Attribute` is several hundred bytes and a
    // rule carries dozens of them (every implicit attribute is in the proto), so without this each
    // queried rule pins tens of kilobytes of dead capacity until hashing ends.
    rule.attribute.shrink_to_fit();
    digest
}

fn hash_attribute(
    attribute: &crate::proto::blaze_query::Attribute,
    ignored: &HashSet<String>,
    skip_urls: bool,
    repository_attributes: Option<&[crate::proto::blaze_query::Attribute]>,
    size_cache: &mut SizeCache,
    hasher: &mut Sha256,
) {
    if attribute.name == "generator_location" || ignored.contains(&attribute.name) {
        return;
    }
    if skip_urls && matches!(attribute.name.as_str(), "url" | "urls") {
        return;
    }
    if let Some(stripped) = repository_attributes
        .and_then(|attributes| without_integrity_pinned_urls(attribute, attributes))
    {
        stripped.encode_with_cache(size_cache, &mut Sha256Sink(hasher));
        return;
    }
    attribute.encode_with_cache(size_cache, &mut Sha256Sink(hasher));
}

fn rule_inputs<'a>(
    rule: &'a Rule,
    use_cquery: bool,
    fine_grained_repos: &FineGrainedRepos,
    canonical_repo_nodes: &HashMap<String, String>,
) -> Vec<Cow<'a, str>> {
    let external_synthetic = rule
        .rule_input
        .iter()
        // Query already includes these inputs below; cquery needs the synthetic copy.
        .filter(|input| use_cquery || !input.starts_with("//external:"))
        .map(|input| transform_external_input(input, fine_grained_repos, canonical_repo_nodes))
        .filter(|input| input.starts_with("//external:"));
    let mut inputs = if use_cquery {
        rule.configured_rule_input
            .iter()
            .map(|input| Cow::Owned(encode_configured_input(input)))
            .chain(external_synthetic)
            .collect::<Vec<_>>()
    } else {
        rule.rule_input
            .iter()
            .map(|input| Cow::Borrowed(input.as_str()))
            .chain(external_synthetic)
            .collect::<Vec<_>>()
    };
    inputs.sort_unstable();
    inputs.dedup();
    inputs
}

/// Whether `label` names a target in an external repository by canonical name (`@@repo//...`),
/// as `bazel cquery` prints every label. `@@//pkg:t` is the main repository.
fn is_canonical_external_label(label: &str) -> bool {
    label.starts_with("@@") && !label.starts_with("@@//")
}

fn needs_repo_nodes(inputs: &[String], canonical_fine: bool) -> bool {
    canonical_fine
        || inputs
            .iter()
            .any(|input| is_canonical_external_label(input))
}

fn external_input_repo<'a>(
    input: &'a str,
    canonical_repo_nodes: &'a HashMap<String, String>,
) -> Option<(&'a str, &'a str)> {
    if is_main_repo(input) || !input.starts_with('@') {
        return None;
    }
    let (repo, _) = input.split_once("//")?;
    let name = repo.trim_start_matches('@');
    let node = if repo.starts_with("@@") {
        canonical_repo_nodes.get(name).map_or(name, String::as_str)
    } else {
        name
    };
    Some((name, node))
}

/// Rewrites an input label in an external repository to the synthetic `//external:<repo>` node
/// `bazel::lower_repositories` produces for that repository, unless the repository is hashed
/// fine-grained, in which case the label is kept and resolved target by target.
///
/// Nodes are named by the apparent repository name the root module sees (`//external:bd_crates`),
/// falling back to the canonical name for modules the root cannot see (`//external:rules_cc+`,
/// #510). `bazel query` prints apparent labels, so the repository name is the node name; `bazel
/// cquery` prints canonical labels (`@@rules_rs++crate+bd_crates//:anyhow`), which
/// `canonical_repo_nodes` (canonical -> node name) translates. Without that translation every
/// cquery-mode edge to a repository node was silently dropped, so a lock file or patch hashed into
/// the node never reached any main-repository target.
pub(crate) fn transform_external_input<'a>(
    input: &'a str,
    fine_grained_repos: &FineGrainedRepos,
    canonical_repo_nodes: &HashMap<String, String>,
) -> Cow<'a, str> {
    let Some((name, node)) = external_input_repo(input, canonical_repo_nodes) else {
        return Cow::Borrowed(input);
    };
    // Match on the full repo name, not a bare string prefix: with hub-and-spoke repos (e.g.
    // rules_python's `@pip` hub and `@pip_<pkg>` spokes), a bare prefix check makes every spoke
    // label look like it belongs to the fine-grained hub, so it is never rewritten to its
    // `//external:<spoke>` seed and changes stop propagating. Users may name the repository by
    // either its apparent name (`@pip`) or, in cquery mode, its canonical name
    // (`@@rules_python++pip+pip`).
    if fine_grained_repos.contains(name, node) {
        return Cow::Borrowed(input);
    }
    Cow::Owned(format!("//external:{node}"))
}

/// The repositories the user fine-grained, indexed for the per-input membership check.
///
/// A repository is fine-grained when the user named it by its apparent name (`@crates`) or its
/// canonical name (`@@rules_rs++crate+crates`), and a label can print it under either. Rule inputs
/// and source files share this, so a repository fine-grained under one name is treated the same
/// way when it is printed under the other.
///
/// The answer depends only on the entries and on `canonical_repo_nodes` (canonical -> node name),
/// never on the input, so both are folded into two sets once. Scanning the entries per input
/// instead made hashing cost external inputs x fine-grained entries (#687). Build one index per
/// (entries, map) pair, outside any per-input or per-rule loop.
#[derive(Debug, Default)]
pub(crate) struct FineGrainedRepos {
    /// The entries, without their leading `@`s.
    names: HashSet<String>,
    /// The `//external:` node of every entry `canonical_repo_nodes` translates.
    nodes: HashSet<String>,
}

impl FineGrainedRepos {
    pub(crate) fn new(
        fine_grained_repos: &BTreeSet<String>,
        canonical_repo_nodes: &HashMap<String, String>,
    ) -> Self {
        let names: HashSet<String> = fine_grained_repos
            .iter()
            .map(|repo| repo.trim_start_matches('@').to_owned())
            .collect();
        let nodes = names
            .iter()
            .filter_map(|name| canonical_repo_nodes.get(name))
            .cloned()
            .collect();
        Self { names, nodes }
    }

    /// Whether a label's repository -- `name` as the label spells it, `node` its `//external:`
    /// node name -- is fine-grained.
    fn contains(&self, name: &str, node: &str) -> bool {
        self.names.contains(name) || self.names.contains(node) || self.nodes.contains(node)
    }
}

fn rule_tags(rule: &Rule) -> HashSet<&str> {
    rule.attribute
        .iter()
        .find(|attribute| attribute.name == "tags")
        .map(|attribute| {
            attribute
                .string_list_value
                .iter()
                .map(String::as_str)
                .collect()
        })
        .unwrap_or_default()
}

fn visibility_package_groups(rule: &Rule) -> Vec<&str> {
    let mut groups = rule
        .attribute
        .iter()
        .find(|attribute| attribute.name == "visibility")
        .map(|attribute| {
            attribute
                .string_list_value
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    groups.retain(|label| {
        !label.starts_with("//visibility:")
            && !label.ends_with(":__pkg__")
            && !label.ends_with(":__subpackages__")
    });
    groups.sort_unstable();
    groups.dedup();
    groups
}

pub fn label_package(label: &str) -> &str {
    label.rsplit_once(':').map_or(label, |(package, _)| package)
}

struct SourceHasher<'a> {
    workspace: &'a Path,
    /// Partial-graph mode: main-repository labels are digested from this tree.
    tree: Option<&'a TreeIndex>,
    content_hashes: Option<&'a BTreeMap<String, String>>,
    modified_filepaths: &'a BTreeSet<PathBuf>,
    fine_grained_external_repos: BTreeSet<String>,
    /// `fine_grained_external_repos` indexed against the resolver's canonical repository nodes.
    /// Built on first use and kept per hasher: clones of one resolver serve hashers with
    /// different fine-grained sets.
    fine_grained_index: OnceLock<FineGrainedRepos>,
    external_resolver: ExternalRepoResolver,
}

impl SourceHasher<'_> {
    fn digest(&self, label: &str, seed: &[u8]) -> Result<DigestBytes> {
        self.digest_source(label, seed, false)
    }

    fn digest_source(
        &self,
        label: &str,
        seed: &[u8],
        configured_source: bool,
    ) -> Result<DigestBytes> {
        self.digest_source_with_observation(label, seed, configured_source, None)
            .map(|(digest, _)| digest)
    }

    fn digest_source_with_observation(
        &self,
        label: &str,
        seed: &[u8],
        configured_source: bool,
        observation: Option<(&Path, &str)>,
    ) -> Result<(DigestBytes, bool)> {
        if let Some(tree) = self.tree {
            if is_main_repo(label) {
                return Ok((partial::source_digest(tree, label, seed), false));
            }
        }
        let Some((path, content_key, materialized)) = self.resolve(label, configured_source)?
        else {
            return Ok((Sha256::digest([]).into(), false));
        };
        let absolute = if path.is_absolute() {
            path
        } else {
            self.workspace.join(path)
        };
        let metadata = fs::metadata(&absolute).ok();
        let executable = metadata.as_ref().is_some_and(metadata_owner_executable);
        let mut hasher = Sha256::new();
        let mut observed = false;
        if let Some(content_hash) = self
            .content_hashes
            .and_then(|hashes| hashes.get(&content_key))
        {
            hasher.update(content_hash.as_bytes());
            hasher.update([1]);
            hasher.update([u8::from(executable)]);
        } else if materialized || metadata.as_ref().is_some_and(fs::Metadata::is_file) {
            let should_hash = self.modified_filepaths.is_empty()
                || self.modified_filepaths.iter().any(|modified| {
                    self.workspace
                        .join(modified)
                        .components()
                        .eq(absolute.components())
                });
            if should_hash {
                let file = hash_file_into(&mut hasher, &absolute).with_context(|| {
                    format!("failed to read source {} ({label})", absolute.display())
                })?;
                observed = observation.is_some_and(|(workspace, location)| {
                    if !is_main_repo(label) {
                        return self.observed_external_file(
                            label,
                            location,
                            &absolute,
                            &file,
                            metadata.as_ref(),
                        );
                    }
                    let Ok(relative) = absolute.strip_prefix(self.workspace) else {
                        return false;
                    };
                    // Bazel canonicalizes the workspace root (for example /var on macOS).
                    // Rebuild only that prefix so a symlink inside the workspace stays unknown.
                    let expected = workspace.join(relative);
                    let selected = Path::new(starlark_stack_path(location));
                    (selected == absolute || selected == expected)
                        && fs::symlink_metadata(&absolute).is_ok_and(|metadata| metadata.is_file())
                        && fs::canonicalize(&absolute).is_ok_and(|canonical| canonical == expected)
                });
            }
            hasher.update([1]);
            hasher.update([u8::from(executable)]);
        } else if metadata.as_ref().is_some_and(fs::Metadata::is_dir) {
            // A label can point at a directory (`srcs = ["testdata"]`). Bazel only tracks the
            // directory itself, but its contents are what the consuming action reads, so hash the
            // tree: otherwise an edit inside it never impacts anything.
            let should_hash = self.modified_filepaths.is_empty()
                || self
                    .modified_filepaths
                    .iter()
                    .any(|modified| self.workspace.join(modified).starts_with(&absolute));
            if should_hash {
                let scoped =
                    label
                        .trim_start_matches('@')
                        .split_once("//")
                        .is_some_and(|(repo, _)| {
                            self.external_resolver
                                .scoped_sources
                                .repositories
                                .contains(repo)
                        });
                hash_directory_tree(&mut hasher, &absolute, scoped).with_context(|| {
                    format!("failed to read source directory {}", absolute.display())
                })?;
            }
            hasher.update([2]);
        } else {
            if self.modified_filepaths.is_empty() {
                eprintln!("[Warn] File {} not found", absolute.display());
            }
            hasher.update([0]);
        }
        hasher.update(seed);
        hasher.update(label.as_bytes());
        Ok((hasher.finalize().into(), observed))
    }

    /// Verify the very file read for the normal digest. Bazel may mount the repository
    /// itself through a symlink; links below that boundary do not establish a regular source.
    #[cfg(unix)]
    fn observed_external_file(
        &self,
        label: &str,
        location: &str,
        path: &Path,
        file: &File,
        before: Option<&fs::Metadata>,
    ) -> bool {
        use std::os::unix::fs::MetadataExt;

        let label = self.external_resolver.canonical_source_label(label);
        let Some((repo, target)) = label
            .strip_prefix("@@")
            .and_then(|name| name.split_once("//"))
        else {
            return false;
        };
        let relative = external_label_path(target);
        if !matches!(
            Path::new(repo).components().next(),
            Some(std::path::Component::Normal(_))
        ) || repo.contains('/')
            || relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return false;
        }
        let root = self
            .external_resolver
            .output_base
            .join("external")
            .join(repo);
        if path != root.join(&relative) {
            return false;
        }
        let (Ok(root), Ok(actual), Ok(current), Ok(opened), Some(before)) = (
            fs::canonicalize(&root),
            fs::canonicalize(path),
            fs::symlink_metadata(path),
            file.metadata(),
            before,
        ) else {
            return false;
        };
        let selected = Path::new(starlark_stack_path(location));
        let snapshot = |m: &fs::Metadata| {
            (
                m.dev(),
                m.ino(),
                m.size(),
                m.mode(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        current.is_file()
            && opened.is_file()
            && actual == root.join(relative)
            && (selected == path || selected == actual)
            && snapshot(before) == snapshot(&opened)
            && snapshot(&opened) == snapshot(&current)
    }

    #[cfg(not(unix))]
    fn observed_external_file(
        &self,
        _label: &str,
        _location: &str,
        _path: &Path,
        _file: &File,
        _before: Option<&fs::Metadata>,
    ) -> bool {
        false
    }

    fn soft_digest(&self, label: &str, seed: &[u8]) -> Result<Option<DigestBytes>> {
        if !is_main_repo(label) {
            return Ok(None);
        }
        if let Some(tree) = self.tree {
            debug_assert!(seed.is_empty());
            return Ok(partial::soft_digest(tree, label));
        }
        let Some((path, _, _)) = self.resolve(label, false)? else {
            return Ok(None);
        };
        let absolute = self.workspace.join(path);
        if !absolute.is_file() {
            return Ok(None);
        }
        self.digest(label, seed).map(Some)
    }

    /// Resolves a Starlark stack path to a stable identifier and the existing source digest.
    fn stack_source(&self, path: &str) -> Result<Option<(String, DigestBytes)>> {
        if !Path::new(path).is_absolute() {
            if path.starts_with("external/") || path.starts_with('@') || path.starts_with("../") {
                return Ok(None);
            }
            return Ok(self
                .soft_digest(&format!("//{path}"), &[])?
                .map(|digest| (path.to_owned(), digest)));
        }
        if let Some(label) = self.external_resolver.stack_sources.get(Path::new(path)) {
            let digest = self.digest_source(label, &[], true)?;
            return Ok((digest != <DigestBytes>::from(Sha256::digest([])))
                .then(|| (label.clone(), digest)));
        }
        let (Ok(absolute), Ok(workspace)) =
            (fs::canonicalize(path), fs::canonicalize(self.workspace))
        else {
            return Ok(None);
        };
        let Ok(relative) = absolute.strip_prefix(workspace) else {
            return Ok(None);
        };
        let Some(relative) = relative.to_str() else {
            return Ok(None);
        };
        let relative = relative.replace('\\', "/");
        Ok(self
            .soft_digest(&format!("//{relative}"), &[])?
            .map(|digest| (relative, digest)))
    }

    /// Binds resolved external stack paths to actual returned source labels.
    fn record_stack_sources(&mut self, targets: &[Target], configured: bool) -> Result<()> {
        self.external_resolver.stack_sources.clear();
        if self.tree.is_some()
            || self.content_hashes.is_some()
            || !self.modified_filepaths.is_empty()
        {
            return Ok(());
        }
        let mut sources = HashMap::new();
        for source in targets
            .iter()
            .filter_map(|target| target.source_file.as_option())
        {
            let label = &source.name;
            if is_main_repo(label) || !(label.ends_with(".bzl") || label.ends_with(".scl")) {
                continue;
            }
            let Some((path, _, _)) = self.resolve(label, configured)? else {
                continue;
            };
            let path = self.workspace.join(path);
            if !path.is_file() {
                continue;
            }
            let label = self.external_resolver.canonical_source_label(label);
            match sources.entry(path) {
                Entry::Occupied(mut entry) => {
                    if &label < entry.get() {
                        entry.insert(label);
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(label);
                }
            }
        }
        self.external_resolver.stack_sources = sources;
        Ok(())
    }

    fn resolve(
        &self,
        label: &str,
        configured_source: bool,
    ) -> Result<Option<(PathBuf, String, bool)>> {
        if let Some(path) = main_repo_path(label) {
            return Ok(Some((
                path.clone(),
                path.to_string_lossy().into_owned(),
                false,
            )));
        }
        if let Some(rest) = label.strip_prefix('@') {
            let canonical = rest.starts_with('@');
            let rest = rest.trim_start_matches('@');
            let Some((repo, target)) = rest.split_once("//") else {
                return Ok(None);
            };
            let paths = || {
                let relative = external_label_path(target);
                let key = PathBuf::from("external").join(repo).join(&relative);
                (relative, key)
            };
            // Read physical files for returned dependency targets, including ordinary
            // aliases whose destinations are outside the fine repository list. Soft labels
            // and source overrides continue to use their normal resolver.
            let observed = self
                .external_resolver
                .scoped_sources
                .queried_files
                .contains(label);
            let read_physical = if self.tree.is_some() {
                observed
            } else {
                self.content_hashes.is_none() && (observed || (configured_source && canonical))
            };
            if read_physical && !repo.is_empty() && self.modified_filepaths.is_empty() {
                let canonical_repo = if canonical {
                    Some(repo)
                } else {
                    self.external_resolver
                        .repo_mapping()
                        .get(repo)
                        .map(String::as_str)
                };
                if let Some(canonical_repo) = canonical_repo {
                    let key = PathBuf::from("external")
                        .join(canonical_repo)
                        .join(external_label_path(target));
                    // A partial snapshot supplies Git blobs through the content map. Keep
                    // its existing resolver when either spelling names a tracked content key.
                    let from_git = self.content_hashes.is_some_and(|hashes| {
                        hashes.contains_key(key.to_string_lossy().as_ref())
                            || hashes.contains_key(paths().1.to_string_lossy().as_ref())
                    });
                    if !from_git {
                        let path = self.external_resolver.output_base.join(&key);
                        match fs::metadata(&path) {
                            Ok(metadata) if metadata.is_file() => {
                                return Ok(Some((path, key.to_string_lossy().into_owned(), true)));
                            }
                            Ok(_) => {}
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::NotFound
                                        | std::io::ErrorKind::NotADirectory
                                ) => {}
                            Err(e) => {
                                return Err(e).with_context(|| {
                                    format!("failed to inspect source {} ({label})", path.display())
                                });
                            }
                        }
                    }
                }
            }
            // The same matching `transform_external_input` applies to the rule's inputs: a label
            // printed under either name (`@crates//...` by `query`, `@@rules_rs++crate+crates//...`
            // by `cquery`) is fine-grained when the user named the repository either way.
            let fine_grained = self.fine_grained_external_repos.contains(repo)
                || (!self.fine_grained_external_repos.is_empty() && {
                    let nodes = self.external_resolver.canonical_repo_nodes();
                    let node = if canonical {
                        nodes.get(repo).map_or(repo, String::as_str)
                    } else {
                        repo
                    };
                    self.fine_grained_index
                        .get_or_init(|| {
                            FineGrainedRepos::new(&self.fine_grained_external_repos, nodes)
                        })
                        .contains(repo, node)
                });
            if !fine_grained {
                return Ok(None);
            }
            let (relative, key) = paths();
            let root = self.external_resolver.resolve(repo)?;
            let path = root.join(relative);
            let file = if self
                .external_resolver
                .scoped_sources
                .repositories
                .contains(repo)
            {
                let metadata = fs::metadata(&path).with_context(|| {
                    format!(
                        "failed to inspect scoped source {} ({label})",
                        path.display()
                    )
                })?;
                if !metadata.is_file() && !metadata.is_dir() {
                    bail!(
                        "scoped source {} ({label}) is neither a regular file nor a directory",
                        path.display()
                    );
                }
                metadata.is_file()
            } else {
                false
            };
            return Ok(Some((path, key.to_string_lossy().into_owned(), file)));
        }
        Ok(None)
    }
}

pub(crate) fn is_main_repo(label: &str) -> bool {
    label.starts_with("//") || label.starts_with("@//") || label.starts_with("@@//")
}

pub(crate) fn main_repo_path(label: &str) -> Option<PathBuf> {
    let body = label
        .strip_prefix("@@//")
        .or_else(|| label.strip_prefix("@//"))
        .or_else(|| label.strip_prefix("//"))?;
    Some(PathBuf::from(
        body.trim_start_matches(':').replace(':', "/"),
    ))
}

fn owner_executable(path: &Path) -> bool {
    fs::metadata(path)
        .as_ref()
        .is_ok_and(metadata_owner_executable)
}

fn metadata_owner_executable(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        !metadata.permissions().readonly()
    }
}

#[derive(Clone, Default)]
struct ExternalRepoResolver {
    scoped_sources: ScopedSources,
    /// Resolved paths of returned external Starlark source files.
    stack_sources: HashMap<PathBuf, String>,
    workspace: PathBuf,
    bazel: PathBuf,
    output_base: PathBuf,
    startup_options: Vec<String>,
    no_bazelrc: bool,
    /// The owning query's cancellation token; see [`BazelOptions::cancellation`].
    cancellation: Option<Arc<Cancellation>>,
    /// Memoizes resolution per apparent repository name. `resolve` is called once
    /// per external source file and can shell out to Bazel, so without this a
    /// repository with N source files costs N Bazel invocations, all of which
    /// serialize on the Bazel server lock.
    resolved: Arc<Mutex<HashMap<String, PathBuf>>>,
    /// Lazily populated apparent -> canonical repository name mapping.
    repo_mapping: Arc<OnceLock<HashMap<String, String>>>,
    /// Successful root mapping captured during this generation, parsed lazily when needed.
    root_mapping: Option<Vec<u8>>,
    /// Lazily populated canonical repository name -> synthetic `//external:` node name, the
    /// inverse of `repo_mapping`; see [`ExternalRepoResolver::canonical_repo_nodes`].
    canonical_repo_nodes: Arc<OnceLock<HashMap<String, String>>>,
}

impl ExternalRepoResolver {
    fn canonical_source_label(&self, label: &str) -> String {
        let Some((repo, target)) = label
            .strip_prefix('@')
            .and_then(|rest| rest.split_once("//"))
        else {
            return label.to_owned();
        };
        if repo.starts_with('@') {
            return label.to_owned();
        }
        let Some(canonical) = self.repo_mapping().get(repo) else {
            return label.to_owned();
        };
        format!("@@{canonical}//{target}")
    }

    /// `output_base` is the one the query already got from `bazel info`; without it this asks.
    fn new(
        options: &BazelOptions,
        root_mapping: Option<Vec<u8>>,
        output_base: Option<PathBuf>,
    ) -> Result<Self> {
        let output_base = if let Some(output_base) = output_base {
            output_base
        } else {
            let mut command = options.command_for_hashing();
            command.arg("info").arg("output_base").stdin(Stdio::null());
            let output = cancel::output(options.cancellation.as_deref(), &mut command)
                .context("failed to determine Bazel output_base")?;
            if !output.status.success() {
                bail!(
                    "bazel info output_base failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
        };
        Ok(Self {
            workspace: options.workspace.clone(),
            bazel: options.bazel.clone(),
            output_base,
            startup_options: options.startup_options.clone(),
            no_bazelrc: options.no_bazelrc,
            cancellation: options.cancellation.clone(),
            root_mapping,
            ..Default::default()
        })
    }

    /// Builds a Bazel command carrying the same startup options `new` used, so
    /// follow-up invocations reach the same server and output base.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.bazel);
        command.current_dir(&self.workspace);
        if self.no_bazelrc {
            command.arg(if cfg!(windows) {
                "--bazelrc=NUL"
            } else {
                "--bazelrc=/dev/null"
            });
        }
        command.args(&self.startup_options);
        command
    }

    fn resolve(&self, repo: &str) -> Result<PathBuf> {
        // The lock is held across resolution so that concurrent hashing threads
        // missing the same repository do not each shell out to Bazel.
        let mut resolved = self
            .resolved
            .lock()
            .map_err(|_| anyhow!("external repository cache was poisoned"))?;
        if let Some(root) = resolved.get(repo) {
            return Ok(root.clone());
        }
        let root = self.resolve_uncached(repo)?;
        resolved.insert(repo.to_owned(), root.clone());
        Ok(root)
    }

    fn resolve_uncached(&self, repo: &str) -> Result<PathBuf> {
        let external = self.output_base.join("external");
        // Under Bzlmod the directory is named after the canonical repository name
        // (`rules_req_compile++requirements+pip_deps`). `bazel mod dump_repo_mapping`
        // reports that name directly and is one invocation for every repository, so
        // it is consulted before any guess from the apparent name and before the
        // `bazel query` fallback below. The mapping has to come first: an apparent
        // `dep` the root maps to a repository rule (`+_repo_rules+dep`) can coexist
        // with a *module* named `dep`, whose directory `external/dep+` the guess
        // below would pick as soon as anything materialized it (#535).
        let canonical = self.repo_mapping().get(repo);
        if let Some(canonical) = canonical {
            let candidate = external.join(canonical);
            if candidate.exists() {
                return Ok(candidate);
            }
        } else {
            // No mapping entry: a WORKSPACE repository, whose directory carries its
            // own name, or a canonical name given directly (`@@dep+`).
            for candidate in [external.join(repo), external.join(format!("{repo}+"))] {
                if candidate.exists() {
                    return Ok(candidate);
                }
            }
        }
        let mut command = self.command();
        command
            .arg("query")
            .arg(format!("@{repo}//..."))
            .arg("--keep_going")
            .arg("--output")
            .arg("location")
            .stdin(Stdio::null());
        let output = cancel::output(self.cancellation.as_deref(), &mut command)?;
        let line = String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .map(str::to_owned);
        if let Some(line) = line {
            if let Some((location, _)) = line.split_once(": ") {
                let location = PathBuf::from(location);
                if let Ok(relative) = location.strip_prefix(&external) {
                    if let Some(canonical) = relative.components().next() {
                        return Ok(external.join(canonical.as_os_str()));
                    }
                }
            }
        }
        Ok(external.join(canonical.map_or(repo, String::as_str)))
    }

    /// Returns the main repository's apparent -> canonical repository mapping,
    /// fetching it at most once. An empty map means the mapping was unavailable
    /// (for example a WORKSPACE-only build), leaving the `bazel query` fallback.
    fn repo_mapping(&self) -> &HashMap<String, String> {
        self.repo_mapping.get_or_init(|| {
            if self
                .cancellation
                .as_deref()
                .is_some_and(Cancellation::is_cancelled)
            {
                return HashMap::new();
            }
            if let Some(root_mapping) = &self.root_mapping {
                return parse_apparent_repo_mapping(&String::from_utf8_lossy(root_mapping));
            }
            let mut command = self.command();
            command
                .arg("mod")
                .arg("dump_repo_mapping")
                .arg("")
                .stdin(Stdio::null());
            match cancel::output(self.cancellation.as_deref(), &mut command) {
                Ok(output) if output.status.success() => {
                    parse_apparent_repo_mapping(&String::from_utf8_lossy(&output.stdout))
                }
                _ => HashMap::new(),
            }
        })
    }

    /// Returns canonical repository name -> the name of the synthetic `//external:<name>` node
    /// `bazel::lower_repositories` emits for it: the root's apparent name for that repository.
    /// A repository mapped under several apparent names has one node per name; the smallest is
    /// chosen so the edge is deterministic. Repositories the root does not map (modules hidden
    /// behind another module, #510) are absent, and their node is named canonically, so callers
    /// fall back to the canonical name itself.
    fn canonical_repo_nodes(&self) -> &HashMap<String, String> {
        self.canonical_repo_nodes
            .get_or_init(|| canonical_repo_nodes(self.repo_mapping()))
    }
}

pub(crate) fn canonical_repo_nodes(mapping: &HashMap<String, String>) -> HashMap<String, String> {
    let mut nodes = HashMap::<String, String>::new();
    for (apparent, canonical) in mapping {
        match nodes.get(canonical) {
            Some(existing) if existing <= apparent => {}
            _ => {
                nodes.insert(canonical.clone(), apparent.clone());
            }
        }
    }
    nodes
}

/// Parses `bazel mod dump_repo_mapping` output, one JSON object of apparent ->
/// canonical repository names per line, into a flat map.
pub(crate) fn parse_apparent_repo_mapping(text: &str) -> HashMap<String, String> {
    let mut mapping = HashMap::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let Some(entries) = value.as_object() else {
            continue;
        };
        for (apparent, canonical) in entries {
            let Some(canonical) = canonical.as_str() else {
                continue;
            };
            if !apparent.is_empty() && !canonical.is_empty() {
                mapping.insert(apparent.clone(), canonical.to_owned());
            }
        }
    }
    mapping
}

trait HashingCommand {
    fn command_for_hashing(&self) -> Command;
}

impl HashingCommand for BazelOptions {
    fn command_for_hashing(&self) -> Command {
        let mut command = Command::new(&self.bazel);
        command.current_dir(&self.workspace);
        if self.no_bazelrc {
            command.arg(if cfg!(windows) {
                "--bazelrc=NUL"
            } else {
                "--bazelrc=/dev/null"
            });
        }
        command.args(&self.startup_options);
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one-shot forms of the functions below, for tests that state the fine-grained set as
    /// the user gives it. Production code builds the [`FineGrainedRepos`] index once per loop.
    fn transform_external_input<'a>(
        input: &'a str,
        fine_grained_repos: &BTreeSet<String>,
        canonical_repo_nodes: &HashMap<String, String>,
    ) -> Cow<'a, str> {
        super::transform_external_input(
            input,
            &FineGrainedRepos::new(fine_grained_repos, canonical_repo_nodes),
            canonical_repo_nodes,
        )
    }

    fn rule_inputs<'a>(
        rule: &'a Rule,
        use_cquery: bool,
        fine_grained_repos: &BTreeSet<String>,
        canonical_repo_nodes: &HashMap<String, String>,
    ) -> Vec<Cow<'a, str>> {
        super::rule_inputs(
            rule,
            use_cquery,
            &FineGrainedRepos::new(fine_grained_repos, canonical_repo_nodes),
            canonical_repo_nodes,
        )
    }
    use crate::proto::blaze_query::{
        attribute, Attribute, ConfiguredRuleInput, GeneratedFile, SourceFile,
    };
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    #[test]
    fn scoped_directory_paths_preserve_distinct_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let hash_path = |path: &[u8], strict| {
            let mut digest = Sha256::new();
            hash_directory_entry_path(&mut digest, Path::new(OsStr::from_bytes(path)), strict)
                .unwrap();
            digest.finalize()
        };
        let first = b"sub/foo\x80";
        let second = b"sub/foo\x81";
        assert_eq!(hash_path(first, false), hash_path(second, false));
        assert_ne!(hash_path(first, true), hash_path(second, true));
        assert_eq!(hash_path(first, true), Sha256::digest(first));
        let unicode = "sub/café.txt".as_bytes();
        assert_eq!(hash_path(unicode, true), Sha256::digest(unicode));
        assert_eq!(hash_path(unicode, true), hash_path(unicode, false));
    }

    #[cfg(unix)]
    #[test]
    fn scoped_directory_keeps_existing_valid_tree_digest() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("foo.txt");
        fs::write(&file, b"hello").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let mut digest = Sha256::new();
        hash_directory_tree(&mut digest, directory.path(), true).unwrap();
        assert_eq!(
            hex::encode(digest.finalize()),
            "ffa8d48b9be2ef65bb03ce061dd4a8cc09854be31f029ccc991f1e4af6efb4ac"
        );
    }

    fn bazel_options(workspace: &Path) -> BazelOptions {
        BazelOptions {
            workspace: workspace.to_path_buf(),
            bazel: PathBuf::from("bazel"),
            startup_options: Vec::new(),
            command_options: Vec::new(),
            cquery_options: Vec::new(),
            use_cquery: false,
            cquery_expression: None,
            cquery_root_expression: None,
            keep_going: false,
            fine_grained_external_repos: BTreeSet::new(),
            label_only_module_extensions: BTreeSet::new(),
            fetch_only_module_extensions: BTreeSet::new(),
            isolated_dependency_root: None,
            follow_alias_inputs: true,
            exclude_external_targets: false,
            exclude_targets_query: None,
            no_bazelrc: true,
            verbose: false,
            cancellation: None,
        }
    }

    #[test]
    fn raw_target_apis_cannot_drop_isolated_repository_inputs() {
        let mut options = hash_options(Path::new("."));
        options.bazel.isolated_dependency_root = Some("@hub".into());
        assert!(options
            .bazel
            .query_all_targets()
            .unwrap_err()
            .to_string()
            .contains("generate_hashes"));
        assert!(hash_targets(&options, vec![])
            .unwrap_err()
            .to_string()
            .contains("generate_hashes"));
    }

    #[cfg(unix)]
    #[test]
    fn repository_inputs_follow_source_executable_permissions_across_workspaces() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("external/source");
        let dir = repo.join("tree");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("patch");
        fs::write(&file, "contents").unwrap();
        let digests = || {
            ["@@source//:tree/patch", "@@source//:tree"]
                .map(|label| repository_input_digest(root.path(), root.path(), label).unwrap())
        };
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let baseline = digests();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o775)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(digests(), baseline);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        let executable = digests();
        assert_ne!(executable[0], baseline[0]);
        assert_ne!(executable[1], baseline[1]);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(digests(), executable);
    }

    #[test]
    fn repository_inputs_are_portable_and_distinguish_absent_files_and_directories() {
        let file = "@@source//:data";
        let mut seen = Vec::new();
        for _ in 0..2 {
            let outer = tempfile::tempdir().unwrap();
            let root = outer.path();
            let get = || repository_input_digest(root, root, file);
            assert!(get().is_err());
            let repo = root.join("external/source");
            fs::create_dir_all(&repo).unwrap();
            for invalid in ["@@source//:../escape", "@@source//pkg", "@@../other//:data"] {
                assert!(repository_input_digest(root, root, invalid).is_err());
            }
            let absent = get().unwrap();
            let path = repo.join("data");
            fs::write(&path, "").unwrap();
            let empty = get().unwrap();
            fs::write(&path, "changed").unwrap();
            let changed = get().unwrap();
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            let dir = get().unwrap();
            fs::write(path.join("child"), "content").unwrap();
            let tree = get().unwrap();
            #[cfg(unix)]
            {
                let child = path.join("child");
                let mode = fs::metadata(&child).unwrap().permissions().mode();
                fs::set_permissions(&child, fs::Permissions::from_mode(mode ^ 0o100)).unwrap();
                assert_ne!(get().unwrap(), tree);
                std::os::unix::fs::symlink(root, path.join("link")).unwrap();
                assert!(get().is_err());
            }
            let values = [absent, empty, changed, dir, tree];
            assert_eq!(values.iter().collect::<HashSet<_>>().len(), values.len());
            seen.push(values);
        }
        assert_eq!(seen[0], seen[1]);
    }

    fn hash_options(workspace: &Path) -> HashOptions {
        HashOptions {
            bazel: bazel_options(workspace),
            content_hashes: None,
            ignored_attributes: HashSet::new(),
            seed_filepaths: BTreeSet::new(),
            modified_filepaths: BTreeSet::new(),
            track_deps: true,
            always_affected_tags: HashSet::new(),
            partial_tree: None,
        }
    }

    #[test]
    fn verified_package_groups_require_the_hashed_membership_and_includes() {
        let workspace = tempfile::tempdir().unwrap();
        let options = hash_options(workspace.path());
        let group = crate::proto::blaze_query::PackageGroup {
            name: "//lib:visible".into(),
            contained_package: vec!["//consumer/...".into()],
            included_package_group: vec!["//lib:other".into()],
            ..Default::default()
        };
        let mut rule = crate::bazel::package_group_rule(&group);
        let mut prepared = PreparedRules::default();
        prepared.extend([(
            rule.name.clone(),
            PreparedRule {
                definition_digest: prehash_rule(&mut rule, &options.ignored_attributes),
                repository_inputs: None,
                loading_inputs: Vec::new(),
            },
            None,
        )]);
        let normal = [rule_target(rule)];
        let verify = |group| {
            ConfiguredCoverage::new(
                VerifiedQuery {
                    targets: vec![Target {
                        r#type: target::Discriminator::PackageGroup,
                        package_group: buffa::MessageField::some(group),
                        ..Default::default()
                    }],
                    aspects: vec![],
                    source_locations: BTreeMap::new(),
                },
                &normal,
                &prepared,
                &options,
            )
        };
        let covered = verify(group.clone());
        assert!(covered.rule_context(&group.name).is_some());
        assert!(covered.requires(&group.name, "//lib:other"));
        let mut edited = group.clone();
        edited.contained_package.clear();
        assert!(verify(edited).rule_context(&group.name).is_none());
        let mut edited = group.clone();
        edited.included_package_group.push("//lib:missing".into());
        assert!(verify(edited).rule_context(&group.name).is_none());
    }

    fn hash_targets_for_test(
        options: &HashOptions,
        targets: Vec<Target>,
        output_base: &Path,
    ) -> Result<HashFileData> {
        hash_targets_with_environment(
            options,
            targets,
            PreparedRules::default(),
            ExternalRepoResolver {
                workspace: options.bazel.workspace.clone(),
                bazel: options.bazel.bazel.clone(),
                output_base: output_base.to_path_buf(),
                ..Default::default()
            },
            Some(r#"{"name":"root"}"#.to_owned()),
            None,
            None,
        )
    }

    fn hash_with_and_without_input_slots(
        options: &HashOptions,
        targets: Vec<Target>,
        output_base: &Path,
    ) -> Result<HashFileData> {
        let reference = hash_targets_for_test(options, targets.clone(), output_base)?;
        let indexed = hash_targets_with_environment(
            options,
            targets,
            PreparedRules::default(),
            ExternalRepoResolver {
                workspace: options.bazel.workspace.clone(),
                bazel: options.bazel.bazel.clone(),
                output_base: output_base.to_path_buf(),
                repo_mapping: Arc::new(OnceLock::from(HashMap::new())),
                ..Default::default()
            },
            Some(r#"{"name":"root"}"#.to_owned()),
            None,
            None,
        )?;
        assert_eq!(indexed.hashes, reference.hashes);
        assert_eq!(indexed.dep_edges, reference.dep_edges);
        Ok(indexed)
    }

    fn source_target(name: &str, subincludes: &[&str]) -> Target {
        let mut target = Target::default();
        target.r#type = target::Discriminator::SourceFile;
        target.source_file = buffa::MessageField::some(SourceFile {
            name: name.to_owned(),
            subinclude: subincludes
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            ..Default::default()
        });
        target
    }

    fn rule_target(rule: Rule) -> Target {
        let mut target = Target::default();
        target.r#type = target::Discriminator::Rule;
        target.rule = buffa::MessageField::some(rule);
        target
    }

    fn generated_target(name: &str, generating_rule: &str) -> Target {
        let mut target = Target::default();
        target.r#type = target::Discriminator::GeneratedFile;
        target.generated_file = buffa::MessageField::some(GeneratedFile {
            name: name.to_owned(),
            generating_rule: generating_rule.to_owned(),
            ..Default::default()
        });
        target
    }

    fn string_list_attribute(name: &str, values: &[&str]) -> Attribute {
        Attribute {
            name: name.to_owned(),
            r#type: attribute::Discriminator::StringList,
            string_list_value: values.iter().map(|value| (*value).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    #[cfg(unix)]
    fn generation_reuses_discovery_outputs() {
        let graph = r#"{"key":"<root>","name":"root","dependencies":[]}"#;
        for (extension_failure, source_repo) in [
            (false, "tool"),
            (true, "tool"),
            (false, "hidden"),
            (true, "hidden"),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            let external = workspace
                .path()
                .join(format!("external/local_config_{source_repo}"));
            fs::create_dir_all(&external).unwrap();
            fs::write(external.join("input"), "mapped input").unwrap();
            let label = format!("@{source_repo}//:input");
            let target = source_target(&label, &[]);
            let mut encoded = Vec::new();
            target.encode_length_delimited(&mut encoded);
            fs::write(workspace.path().join("targets.pb"), encoded).unwrap();
            let script = workspace.path().join("fake-bazel.sh");
            let graph_result = if extension_failure {
                "echo 'ERROR: Results may be incomplete as 1 extension failed.' >&2; exit 2"
            } else {
                "exit 0"
            };
            crate::test_support::write_executable(
                &script,
                &format!(
                    r#"#!/bin/sh
case "$1 $2" in
  "mod dump_repo_mapping")
    printf '%s\n' mapping >> "$PWD/mapping-calls"
    printf '%s\n' '{{"tool":"local_config_tool","hidden":"local_config_hidden"}}'
    ;;
  "mod graph")
    printf '%s\n' graph >> "$PWD/graph-calls"
    printf '%s\n' '{graph}'
    {graph_result}
    ;;
  "version ") printf '%s\n' 'Build label: 8.7.0' ;;
  "info output_base") printf '%s\n' "$PWD" ;;
  "query "*)
    while [ "$1" != --output_file ]; do shift; done
    cp "$PWD/targets.pb" "$2"
    ;;
  *) exit 80 ;;
esac
"#,
                ),
            );
            let mut options = hash_options(workspace.path());
            options.bazel.bazel = script;
            options.bazel.no_bazelrc = false;
            options
                .bazel
                .fine_grained_external_repos
                .insert("@tool".into());
            let calls = workspace.path().join("graph-calls");
            let mapping_calls = workspace.path().join("mapping-calls");

            let generated = generate_hashes(&options).unwrap();
            assert_eq!(generated.hashes.len(), 1);
            assert_eq!(generated.module_graph_json.as_deref(), Some(graph));
            assert_eq!(
                fs::read_to_string(&calls).unwrap().lines().count(),
                1,
                "extension_failure={extension_failure}, source_repo={source_repo}"
            );
            assert_eq!(
                fs::read_to_string(&mapping_calls).unwrap().lines().count(),
                1,
                "the resolver reuses the unfiltered root mapping"
            );

            let direct = hash_targets(&options, vec![target.clone()]).unwrap();
            assert_eq!(direct.hashes, generated.hashes);
            assert_eq!(direct.module_graph_json, generated.module_graph_json);
            assert_eq!(
                fs::read_to_string(&calls).unwrap().lines().count(),
                2,
                "direct hashing still reads the graph"
            );
            assert_eq!(
                fs::read_to_string(&mapping_calls).unwrap().lines().count(),
                2,
                "direct hashing still reads the root mapping"
            );
            fs::write(external.join("input"), "changed input").unwrap();
            let changed = hash_targets(&options, vec![target]).unwrap();
            assert_ne!(
                direct.hashes[&label].direct_hash,
                changed.hashes[&label].direct_hash
            );
        }
    }

    /// Without Bzlmod there is no module graph. Discovery already has Bazel say so once, so
    /// generation asks `bazel mod graph` exactly once, whether or not a MODULE.bazel file makes
    /// discovery ask for the JSON graph first.
    #[test]
    #[cfg(unix)]
    fn generation_asks_once_for_a_module_graph_bzlmod_disables() {
        for module_file in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            if module_file {
                fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
            }
            fs::create_dir_all(workspace.path().join("app")).unwrap();
            fs::write(workspace.path().join("app/input"), "input").unwrap();
            let target = source_target("//app:input", &[]);
            let mut encoded = Vec::new();
            target.encode_length_delimited(&mut encoded);
            fs::write(workspace.path().join("targets.pb"), encoded).unwrap();
            let script = workspace.path().join("fake-bazel.sh");
            crate::test_support::write_executable(
                &script,
                r#"#!/bin/sh
case "$1 $2" in
  "mod dump_repo_mapping")
    printf '%s\n' mapping >> "$PWD/mod-calls"
    echo 'ERROR: Bzlmod has to be enabled for mod command to work.' >&2
    exit 2
    ;;
  "mod graph")
    printf '%s\n' "$*" >> "$PWD/mod-calls"
    echo 'ERROR: Bzlmod has to be enabled for mod command to work.' >&2
    exit 2
    ;;
  "version ") printf '%s\n' 'Build label: 8.7.0' ;;
  "info output_base") printf '%s\n' "$PWD" ;;
  "query "*)
    while [ "$1" != --output_file ]; do shift; done
    cp "$PWD/targets.pb" "$2"
    ;;
  *) exit 80 ;;
esac
"#,
            );
            let mut options = hash_options(workspace.path());
            options.bazel.bazel = script;
            options.bazel.no_bazelrc = false;

            let generated = generate_hashes(&options).unwrap();
            assert_eq!(generated.hashes.len(), 1);
            assert_eq!(generated.module_graph_json, None);
            let calls = fs::read_to_string(workspace.path().join("mod-calls")).unwrap();
            let graph_calls = calls.lines().filter(|call| call.contains("graph")).count();
            assert_eq!(graph_calls, 1, "module_file={module_file}: {calls}");
            assert_eq!(calls.lines().filter(|call| *call == "mapping").count(), 1);

            // Hashing targets handed in directly still asks for the graph itself.
            let direct = hash_targets(&options, vec![target.clone()]).unwrap();
            assert_eq!(direct.hashes, generated.hashes);
            let calls = fs::read_to_string(workspace.path().join("mod-calls")).unwrap();
            assert_eq!(
                calls.lines().filter(|call| call.contains("graph")).count(),
                2
            );
        }
    }

    /// When `bazel info` shows Bzlmod is off, generation asks `bazel mod` nothing: discovery
    /// skips its probes and the hashing pass knows there is no module graph. A bazelrc line only
    /// `bazel info` reads (`build`) may disagree with `bazel mod`, so the probes are back.
    #[test]
    #[cfg(unix)]
    fn generation_skips_bazel_mod_when_bazel_info_shows_bzlmod_off() {
        for (bazelrc, mod_calls) in [
            (None, 0),
            (
                Some("common --noenable_bzlmod\n# build --enable_bzlmod\n"),
                0,
            ),
            (Some("build --noenable_bzlmod\n"), 2),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
            if let Some(bazelrc) = bazelrc {
                fs::write(workspace.path().join(".bazelrc"), bazelrc).unwrap();
            }
            fs::create_dir_all(workspace.path().join("app")).unwrap();
            fs::write(workspace.path().join("app/input"), "input").unwrap();
            let target = source_target("//app:input", &[]);
            let mut encoded = Vec::new();
            target.encode_length_delimited(&mut encoded);
            fs::write(workspace.path().join("targets.pb"), encoded).unwrap();
            let script = workspace.path().join("fake-bazel.sh");
            fs::write(
                &script,
                r#"#!/bin/sh
case "$1" in
  mod)
    printf '%s\n' "$*" >> "$PWD/mod-calls"
    echo 'ERROR: Bzlmod has to be enabled for mod command to work.' >&2
    exit 2
    ;;
  info)
    printf 'release: release 8.8.2\noutput_base: %s\nstarlark-semantics: StarlarkSemantics{enable_bzlmod=false, enable_workspace=true}\n' "$PWD"
    ;;
  query)
    while [ "$1" != --output_file ]; do shift; done
    cp "$PWD/targets.pb" "$2"
    ;;
  *) exit 80 ;;
esac
"#,
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            let mut options = hash_options(workspace.path());
            options.bazel.bazel = script;
            options.bazel.no_bazelrc = false;

            let generated = generate_hashes(&options).unwrap();
            assert_eq!(generated.hashes.len(), 1);
            assert_eq!(generated.module_graph_json, None);
            let calls = fs::read_to_string(workspace.path().join("mod-calls")).unwrap_or_default();
            assert_eq!(calls.lines().count(), mod_calls, "{bazelrc:?}: {calls}");
        }
    }

    #[test]
    fn canonical_rule_inputs_are_sorted_and_configuration_sensitive() {
        let rule = Rule {
            rule_input: vec!["//external:repo".into()],
            configured_rule_input: vec![
                ConfiguredRuleInput {
                    label: Some("//b:b".into()),
                    configuration_checksum: Some("2".into()),
                    ..Default::default()
                },
                ConfiguredRuleInput {
                    label: Some("//a:a".into()),
                    configuration_checksum: Some("1".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            rule_inputs(&rule, true, &BTreeSet::new(), &HashMap::new()),
            [
                String::from("//a:a|1"),
                String::from("//b:b|2"),
                String::from("//external:repo"),
            ]
        );
        assert_eq!(
            rule_inputs(&rule, false, &BTreeSet::new(), &HashMap::new()),
            ["//external:repo"]
        );
    }

    #[test]
    fn rule_digest_ignores_generator_location_and_attribute_order() {
        fn attribute(name: &str, value: &str) -> Attribute {
            Attribute {
                name: name.into(),
                r#type: attribute::Discriminator::String,
                string_value: Some(value.into()),
                ..Default::default()
            }
        }
        let mut first = Rule {
            name: "//:x".into(),
            rule_class: "genrule".into(),
            attribute: vec![
                attribute("z", "1"),
                attribute("generator_location", "old"),
                attribute("a", "2"),
            ],
            ..Default::default()
        };
        let mut second = first.clone();
        second.attribute.reverse();
        second.attribute[1].string_value = Some("new".into());
        assert_eq!(
            rule_definition_digest(&first, &HashSet::new()),
            rule_definition_digest(&second, &HashSet::new())
        );
        first.attribute[0].string_value = Some("changed".into());
        assert_ne!(
            rule_definition_digest(&first, &HashSet::new()),
            rule_definition_digest(&second, &HashSet::new())
        );
    }

    #[test]
    fn encoded_attributes_hash_like_decoded_ones() {
        let string_list = |name: &str, values: &[&str]| Attribute {
            name: name.into(),
            r#type: attribute::Discriminator::StringList,
            string_list_value: values.iter().map(|value| (*value).into()).collect(),
            ..Default::default()
        };
        let full = Rule {
            name: "//pkg:x".into(),
            rule_class: "genrule".into(),
            skylark_environment_hash_code: Some("env".into()),
            // Unsorted, with an ignored attribute and generator_location, which are skipped.
            attribute: vec![
                string_list("srcs", &["a.txt"]),
                string_list("tags", &["manual"]),
                string_list("ignored_attr", &["x"]),
                string_list("generator_location", &["pkg/BUILD:1"]),
                string_list("visibility", &["//visibility:public"]),
                Attribute {
                    name: "cmd".into(),
                    r#type: attribute::Discriminator::String,
                    string_value: Some("echo hi".into()),
                    explicitly_specified: Some(true),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let ignored = HashSet::from(["ignored_attr".to_owned()]);
        let encodings = full
            .attribute
            .iter()
            .map(|attribute| (attribute.name.clone(), attribute.encode_to_vec()))
            .collect::<Vec<_>>();
        let encoded = encodings
            .iter()
            .enumerate()
            .filter(|(_, (name, _))| name != "tags" && name != "visibility")
            .map(|(position, (name, bytes))| EncodedAttribute {
                position,
                name,
                bytes,
            })
            .collect::<Vec<_>>();
        let mut lean = full.clone();
        lean.attribute
            .retain(|attribute| attribute.name == "tags" || attribute.name == "visibility");

        let expected = rule_definition_digest(&full, &ignored);
        assert_eq!(
            rule_definition_digest_encoded(&lean, &encoded, &ignored),
            expected
        );
        assert_eq!(
            prehash_encoded_rule(&mut lean, &encoded, &ignored),
            expected
        );
        assert_eq!(
            lean.attribute
                .iter()
                .map(|attribute| attribute.name.as_str())
                .collect::<Vec<_>>(),
            ["tags", "visibility"]
        );
        // Every attribute encoded gives the same digest too.
        let all_encoded = encodings
            .iter()
            .enumerate()
            .map(|(position, (name, bytes))| EncodedAttribute {
                position,
                name,
                bytes,
            })
            .collect::<Vec<_>>();
        let bare = Rule {
            attribute: Vec::new(),
            ..full.clone()
        };
        assert_eq!(
            rule_definition_digest_encoded(&bare, &all_encoded, &ignored),
            expected
        );
    }

    #[test]
    fn streamed_rule_preprocessing_preserves_definition_digest() {
        let mut rule = Rule {
            name: "//:x".into(),
            rule_class: "genrule".into(),
            attribute: vec![
                Attribute {
                    name: "tags".into(),
                    r#type: attribute::Discriminator::StringList,
                    string_list_value: vec!["manual".into()],
                    ..Default::default()
                },
                Attribute {
                    name: "cmd".into(),
                    r#type: attribute::Discriminator::String,
                    string_value: Some("echo hi".into()),
                    ..Default::default()
                },
                Attribute {
                    name: "visibility".into(),
                    r#type: attribute::Discriminator::StringList,
                    string_list_value: vec!["//visibility:public".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let expected = rule_definition_digest(&rule, &HashSet::new());

        let actual = prehash_rule(&mut rule, &HashSet::new());

        assert_eq!(actual, expected);
        assert_eq!(
            rule.attribute
                .iter()
                .map(|attribute| attribute.name.as_str())
                .collect::<Vec<_>>(),
            ["tags", "visibility"]
        );
        // The dropped attributes' slots are released, not just their contents.
        assert_eq!(rule.attribute.capacity(), rule.attribute.len());
    }

    #[test]
    fn projected_filegroup_definition_requires_synthetic_attribute_evidence() {
        let mut rule = Rule::default();
        assert_eq!(projected_filegroup_definition(&rule), None);
        rule.attribute.push(Attribute {
            name: "$internal_attr_hash".into(),
            r#type: AttributeKind::String,
            ..Default::default()
        });
        assert_eq!(projected_filegroup_definition(&rule), None);
        rule.attribute[0].string_value = Some(String::new());
        assert_eq!(projected_filegroup_definition(&rule), None);
        rule.attribute[0].string_value = Some("opaque".into());
        assert_eq!(
            projected_filegroup_definition(&rule),
            Some(rule_definition_digest(&rule, &HashSet::new()))
        );
        rule.attribute[0].r#type = AttributeKind::Label;
        assert_eq!(projected_filegroup_definition(&rule), None);
        rule.attribute[0].r#type = AttributeKind::String;
        rule.attribute.push(rule.attribute[0].clone());
        assert_eq!(projected_filegroup_definition(&rule), None);
    }

    #[test]
    fn streamed_rule_preprocessing_releases_unused_attribute_storage() {
        let mut rule = Rule {
            attribute: vec![Attribute {
                name: "$internal_attr_hash".into(),
                r#type: attribute::Discriminator::String,
                string_value: Some("value".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ignored = HashSet::new();
        let expected = rule_definition_digest(&rule, &ignored);

        assert_eq!(prehash_rule(&mut rule, &ignored), expected);
        assert_eq!(rule.attribute.capacity(), 0);
    }

    #[test]
    fn opaque_external_input_maps_to_synthetic_target() {
        assert_eq!(
            transform_external_input("@maven//:guava", &BTreeSet::new(), &HashMap::new()),
            "//external:maven"
        );
    }

    // `bazel cquery` prints canonical labels. The synthetic repository nodes are named by the
    // root's apparent names (or by canonical name for modules the root cannot see, #510), so a
    // canonical input has to be translated or its edge silently vanishes: hashbench (2026-10-18)
    // caught a rules_multitool lockfile bump that query mode reported and cquery mode missed.
    #[test]
    fn canonical_external_inputs_map_to_the_apparent_repository_node() {
        let nodes = HashMap::from([
            ("rules_rs+".to_owned(), "rules_rs".to_owned()),
            (
                "rules_rs++crate+bd_crates".to_owned(),
                "bd_crates".to_owned(),
            ),
            (
                "rules_multitool++multitool+multitool".to_owned(),
                "multitool".to_owned(),
            ),
        ]);
        let none = BTreeSet::new();
        // A module the root declares with bazel_dep.
        assert_eq!(
            transform_external_input("@@rules_rs+//:defs.bzl", &none, &nodes),
            "//external:rules_rs"
        );
        // A repository generated by a module extension, visible under its use_repo name.
        assert_eq!(
            transform_external_input(
                "@@rules_rs++crate+bd_crates//:anyhow-1.0.104",
                &none,
                &nodes
            ),
            "//external:bd_crates"
        );
        assert_eq!(
            transform_external_input(
                "@@rules_multitool++multitool+multitool//tools/foo:foo",
                &none,
                &nodes
            ),
            "//external:multitool"
        );
        // A module the root cannot see keeps its canonical name, matching the node lowered for it.
        assert_eq!(
            transform_external_input("@@rules_cc+//cc:defs.bzl", &none, &nodes),
            "//external:rules_cc+"
        );
        // Main-repository labels are never external, canonical or not.
        assert_eq!(
            transform_external_input("@@//src:bazel-diff", &none, &nodes),
            "@@//src:bazel-diff"
        );
        assert!(is_canonical_external_label("@@rules_rs+//:defs.bzl"));
        assert!(!is_canonical_external_label("@@//src:bazel-diff"));
        assert!(!is_canonical_external_label("@rules_rs//:defs.bzl"));
        assert!(!is_canonical_external_label("//src:bazel-diff"));

        // WORKSPACE-style apparent labels never consult the translation.
        assert_eq!(
            transform_external_input("@rules_rs//:defs.bzl", &none, &nodes),
            "//external:rules_rs"
        );

        // A fine-grained repository is left alone whether the user named it by apparent or by
        // canonical name, in either label form.
        let apparent = BTreeSet::from(["@bd_crates".to_owned()]);
        let canonical = BTreeSet::from(["@@rules_rs++crate+bd_crates".to_owned()]);
        for fine_grained in [&apparent, &canonical] {
            assert_eq!(
                transform_external_input(
                    "@@rules_rs++crate+bd_crates//:anyhow-1.0.104",
                    fine_grained,
                    &nodes
                ),
                "@@rules_rs++crate+bd_crates//:anyhow-1.0.104"
            );
            assert_eq!(
                transform_external_input("@bd_crates//:anyhow-1.0.104", fine_grained, &nodes),
                "@bd_crates//:anyhow-1.0.104"
            );
        }
        // ... but a repository that merely shares a prefix with it is still rewritten.
        assert_eq!(
            transform_external_input("@@rules_rs++crate+bd_crates_other//:x", &apparent, &nodes),
            "//external:rules_rs++crate+bd_crates_other"
        );
    }

    /// The per-entry scan [`FineGrainedRepos`] replaced (#687), kept as the oracle: the index must
    /// answer exactly what scanning every entry did.
    fn scan_names_fine_grained_repo(
        name: &str,
        node: &str,
        fine_grained_repos: &BTreeSet<String>,
        canonical_repo_nodes: &HashMap<String, String>,
    ) -> bool {
        fine_grained_repos.iter().any(|repo| {
            let repo = repo.trim_start_matches('@');
            repo == name
                || repo == node
                || canonical_repo_nodes
                    .get(repo)
                    .is_some_and(|repo_node| repo_node == node)
        })
    }

    #[test]
    fn fine_grained_index_answers_what_the_per_entry_scan_did() {
        // Two apparent names for one repository, a module the root maps, and repositories it
        // does not map at all.
        let nodes = HashMap::from([
            ("rules_rs+".to_owned(), "rules_rs".to_owned()),
            ("rules_rs++crate+crates".to_owned(), "crates".to_owned()),
            ("owner++pulls+pull_0".to_owned(), "pull_0".to_owned()),
            ("owner++pulls+pull_1".to_owned(), "pull_0".to_owned()),
        ]);
        let empty = HashMap::new();
        let repos = [
            "crates",
            "rules_rs",
            "rules_rs+",
            "rules_rs++crate+crates",
            "rules_rs++crate+crates_other",
            "owner++pulls+pull_0",
            "owner++pulls+pull_1",
            "pull_0",
            "hidden++ext+repo",
            "unrelated",
        ];
        // Every repository under every spelling an entry can take, alone and in pairs, plus the
        // empty set.
        let entries: Vec<String> = repos
            .iter()
            .flat_map(|repo| ["", "@", "@@"].map(|prefix| format!("{prefix}{repo}")))
            .collect();
        let mut sets = vec![BTreeSet::new()];
        for (i, first) in entries.iter().enumerate() {
            sets.push(BTreeSet::from([first.clone()]));
            for second in &entries[i + 1..] {
                sets.push(BTreeSet::from([first.clone(), second.clone()]));
            }
        }
        for mapping in [&nodes, &empty] {
            for fine in &sets {
                let index = FineGrainedRepos::new(fine, mapping);
                for name in repos {
                    // A label's node is its own name or what the map translates it to; the
                    // check must also agree on pairs no label produces.
                    for node in repos {
                        assert_eq!(
                            index.contains(name, node),
                            scan_names_fine_grained_repo(name, node, fine, mapping),
                            "name {name:?}, node {node:?}, fine-grained {fine:?}, \
                             translated: {}",
                            !mapping.is_empty()
                        );
                    }
                }
            }
        }
    }

    /// Issue #687: deciding whether an external rule input belongs to a fine-grained repository
    /// scanned the whole `--fineGrainedHashExternalReposFile` set, with a `canonical_repo_nodes`
    /// lookup per entry, once per input. Most inputs name repositories that are not fine-grained,
    /// so every one of them paid for the full scan and hashing cost grew as external inputs x
    /// fine-grained entries (520 of 833 post-query CPU seconds on the reporter's monorepo).
    ///
    /// The shape is the reporter's: canonically spelled entries for one extension's repositories,
    /// and a rule whose inputs all point at other repositories. Growing the fine-grained set from
    /// one entry to 2,000 must not change what an input costs. The bound is a ratio of two
    /// best-of-five timings taken in the same process, so it holds in any build mode: the scan is
    /// two to three orders of magnitude over it, a set lookup is at parity.
    #[test]
    #[cfg_attr(miri, ignore = "wall-clock scaling check")]
    fn fine_grained_check_cost_does_not_grow_with_the_number_of_fine_grained_repos() {
        const FINE_GRAINED_REPOS: usize = 2_000;
        const EXTERNAL_INPUTS: usize = 2_000;
        const MAX_SLOWDOWN: f64 = 10.0;

        let canonical = |i: usize| format!("owner++pulls+pull_{i}");
        let nodes: HashMap<String, String> = (0..FINE_GRAINED_REPOS)
            .map(|i| (canonical(i), format!("pull_{i}")))
            .collect();
        let one = BTreeSet::from([format!("@@{}", canonical(0))]);
        let many: BTreeSet<String> = (0..FINE_GRAINED_REPOS)
            .map(|i| format!("@@{}", canonical(i)))
            .collect();
        let rule = Rule {
            name: "//pkg:consumer".into(),
            rule_class: "sh_library".into(),
            rule_input: (0..EXTERNAL_INPUTS)
                .map(|i| format!("@lib_{i}//:lib"))
                .collect(),
            ..Default::default()
        };

        let best_of_five = |fine: &BTreeSet<String>| {
            let fine = FineGrainedRepos::new(fine, &nodes);
            (0..5)
                .map(|_| {
                    let started = Instant::now();
                    let inputs = super::rule_inputs(&rule, false, &fine, &nodes);
                    let elapsed = started.elapsed();
                    // No input is in a fine-grained repository: each keeps its raw label and
                    // gains its `//external:` node, whatever the size of the set.
                    assert_eq!(inputs.len(), 2 * EXTERNAL_INPUTS);
                    elapsed
                })
                .min()
                .unwrap()
        };
        let baseline = best_of_five(&one);
        let scaled = best_of_five(&many);
        let slowdown = scaled.as_secs_f64() / baseline.as_secs_f64().max(f64::EPSILON);
        assert!(
            slowdown < MAX_SLOWDOWN,
            "{EXTERNAL_INPUTS} external inputs took {scaled:?} against {FINE_GRAINED_REPOS} \
             fine-grained repositories and {baseline:?} against one: {slowdown:.0}x slower, \
             so the check is linear in the fine-grained set (issue #687)"
        );
    }

    /// Issue #522 end to end through the hasher: `//:consumer` names `@@dep+//:data` (as cquery
    /// prints `@dep//:data`), and `dep` is patched through `single_version_override`, so the
    /// patch is hashed into `//external:dep`. Editing the patch must flip the consumer.
    #[test]
    fn single_version_override_patch_reaches_consumer_under_cquery() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let mut options = hash_options(workspace.path());
        options.bazel.use_cquery = true;
        let hash = |patch_hash: &str| {
            hash_targets_with_environment(
                &options,
                vec![
                    rule_target(Rule {
                        name: "@@//:consumer".into(),
                        rule_class: "filegroup".into(),
                        rule_input: vec!["@@dep+//:data".into()],
                        configured_rule_input: vec![configured_input("@@dep+//:data", Some("aa"))],
                        ..Default::default()
                    }),
                    rule_target(Rule {
                        name: "@@dep+//:data|aa".into(),
                        rule_class: "filegroup".into(),
                        rule_input: vec!["@@dep+//:data.txt".into()],
                        ..Default::default()
                    }),
                    rule_target(Rule {
                        name: "//external:dep".into(),
                        rule_class: "http_archive".into(),
                        attribute: vec![Attribute {
                            name: "_bazel_diff_local_inputs_hash".into(),
                            r#type: attribute::Discriminator::String,
                            string_value: Some(patch_hash.to_owned()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                ],
                PreparedRules::default(),
                ExternalRepoResolver {
                    workspace: options.bazel.workspace.clone(),
                    bazel: options.bazel.bazel.clone(),
                    output_base: output_base.clone(),
                    repo_mapping: Arc::new(OnceLock::from(HashMap::from([(
                        "dep".to_owned(),
                        "dep+".to_owned(),
                    )]))),
                    ..Default::default()
                },
                Some(r#"{"name":"root"}"#.to_owned()),
                None,
                None,
            )
            .unwrap()
        };
        let before = hash("patch-v1");
        assert_eq!(
            before.dep_edges["@@//:consumer"],
            ["//external:dep", "@@dep+//:data"]
        );
        assert_eq!(before.dep_edges["@@dep+//:data"], ["//external:dep"]);
        let after = hash("patch-v2");
        assert_ne!(
            before.hashes["@@//:consumer"].hash,
            after.hashes["@@//:consumer"].hash
        );
    }

    /// The fine-grained half of the apparent-name rule: a source file named by canonical label
    /// resolves inside the repository when the user listed the repository's apparent name.
    #[test]
    fn fine_grained_source_resolves_canonical_labels_by_apparent_name() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        let repo_root = output_base
            .join("external")
            .join("rules_jvm_external++maven+maven");
        fs::create_dir_all(&repo_root).unwrap();
        fs::write(repo_root.join("guava.jar"), "jar").unwrap();
        let resolver = ExternalRepoResolver {
            workspace: workspace.path().to_path_buf(),
            bazel: PathBuf::from("bazel"),
            output_base,
            repo_mapping: Arc::new(OnceLock::from(HashMap::from([(
                "maven".to_owned(),
                "rules_jvm_external++maven+maven".to_owned(),
            )]))),
            ..Default::default()
        };
        let modified = BTreeSet::new();
        let hasher = |fine_grained: &[&str]| SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &modified,
            fine_grained_external_repos: fine_grained.iter().map(|r| (*r).to_owned()).collect(),
            external_resolver: resolver.clone(),
        };
        let label = "@@rules_jvm_external++maven+maven//:guava.jar";
        for fine_grained in [&["maven"][..], &["rules_jvm_external++maven+maven"][..]] {
            let (path, key, _) = hasher(fine_grained).resolve(label, false).unwrap().unwrap();
            assert_eq!(path, repo_root.join("guava.jar"), "{fine_grained:?}");
            assert_eq!(
                key, "external/rules_jvm_external++maven+maven/guava.jar",
                "{fine_grained:?}"
            );
        }
        // Neither name listed: the label is opaque, as before.
        assert!(hasher(&["other"]).resolve(label, false).unwrap().is_none());
        assert!(hasher(&[]).resolve(label, false).unwrap().is_none());
        // An apparent label, as `query` prints it, resolves under the canonical name too.
        let (path, _, _) = hasher(&["rules_jvm_external++maven+maven"])
            .resolve("@maven//:guava.jar", false)
            .unwrap()
            .unwrap();
        assert_eq!(path, repo_root.join("guava.jar"));
        assert!(hasher(&["other"])
            .resolve("@maven//:guava.jar", false)
            .unwrap()
            .is_none());
        #[cfg(unix)]
        {
            let loop_path = repo_root.join("loop");
            std::os::unix::fs::symlink("loop", &loop_path).unwrap();
            let label = "@@rules_jvm_external++maven+maven//:loop";
            let error = hasher(&[]).digest_source(label, b"", true).unwrap_err();
            let message = error.to_string();
            assert!(message.contains(label) && message.contains(loop_path.to_str().unwrap()));
        }
    }

    #[test]
    fn starlark_stack_paths_preserve_optional_locations() {
        for (frame, expected) in [
            ("tools/defs.bzl:12:4: macro", "tools/defs.bzl"),
            ("tools/defs.bzl:12: macro", "tools/defs.bzl"),
            ("tools/defs.bzl: macro", "tools/defs.bzl"),
            ("tools/defs.bzl", "tools/defs.bzl"),
            (
                r"C:\repo\tools\defs.bzl:12:4: macro",
                r"C:\repo\tools\defs.bzl",
            ),
        ] {
            assert_eq!(starlark_stack_path(frame), expected, "{frame}");
        }
    }

    #[test]
    fn absolute_stack_sources_use_stable_labels() {
        let workspace = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join("tools")).unwrap();
        let workspace_source = workspace.path().join("tools/defs.bzl");
        fs::write(&workspace_source, "workspace").unwrap();
        let external_source = output.path().join("external/dep+/defs.bzl");
        fs::create_dir_all(external_source.parent().unwrap()).unwrap();
        fs::write(&external_source, "external").unwrap();
        let modified = BTreeSet::new();
        let mut hasher = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::from(["dep_alias".to_owned()]),
            external_resolver: ExternalRepoResolver {
                output_base: output.path().to_path_buf(),
                repo_mapping: Arc::new(OnceLock::from(HashMap::from([(
                    "dep_alias".to_owned(),
                    "dep+".to_owned(),
                )]))),
                ..Default::default()
            },
        };
        let relative = hasher.stack_source("tools/defs.bzl").unwrap().unwrap();
        assert_eq!(relative.0, "tools/defs.bzl");
        assert_eq!(
            relative,
            hasher
                .stack_source(workspace_source.to_str().unwrap())
                .unwrap()
                .unwrap()
        );
        hasher
            .record_stack_sources(
                &[
                    source_target("@dep_alias//:defs.bzl", &[]),
                    source_target("@@dep+//:defs.bzl", &[]),
                ],
                true,
            )
            .unwrap();
        let (label, before) = hasher
            .stack_source(external_source.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(label, "@@dep+//:defs.bzl");
        fs::write(&external_source, "changed").unwrap();
        let (_, after) = hasher
            .stack_source(external_source.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_ne!(before, after);
        #[cfg(unix)]
        {
            let alias = output.path().join("external/alias+/defs.bzl");
            fs::create_dir_all(alias.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink("../dep+/defs.bzl", &alias).unwrap();
            hasher
                .record_stack_sources(
                    &[
                        source_target("@@dep+//:defs.bzl", &[]),
                        source_target("@@alias+//:defs.bzl", &[]),
                    ],
                    true,
                )
                .unwrap();
            assert_eq!(
                hasher
                    .stack_source(external_source.to_str().unwrap())
                    .unwrap()
                    .unwrap()
                    .1,
                after
            );
            assert_eq!(
                hasher
                    .stack_source(alias.to_str().unwrap())
                    .unwrap()
                    .unwrap()
                    .0,
                "@@alias+//:defs.bzl"
            );
        }
        let outside = output.path().join("outside.bzl");
        fs::write(&outside, "outside").unwrap();
        assert!(hasher
            .stack_source(outside.to_str().unwrap())
            .unwrap()
            .is_none());
    }

    #[test]
    fn canonical_repo_nodes_invert_the_repo_mapping_deterministically() {
        let resolver = ExternalRepoResolver {
            repo_mapping: Arc::new(OnceLock::from(HashMap::from([
                ("rules_rs".to_owned(), "rules_rs+".to_owned()),
                (
                    "bd_crates".to_owned(),
                    "rules_rs++crate+bd_crates".to_owned(),
                ),
                // Two apparent names for one repository: the node picked is the smallest.
                ("zz_alias".to_owned(), "rules_cc+".to_owned()),
                ("cc_rules".to_owned(), "rules_cc+".to_owned()),
            ]))),
            ..Default::default()
        };
        let nodes = resolver.canonical_repo_nodes();
        assert_eq!(nodes["rules_rs+"], "rules_rs");
        assert_eq!(nodes["rules_rs++crate+bd_crates"], "bd_crates");
        assert_eq!(nodes["rules_cc+"], "cc_rules");
        assert_eq!(nodes.len(), 3);
        assert!(std::ptr::eq(nodes, resolver.canonical_repo_nodes()));
    }

    /// End to end through the hasher: under cquery, a main-repository rule whose input lives in
    /// an extension repository reaches that repository's `//external:` node, so a change hashed
    /// into the node (a lock file, a patch) flips the rule.
    #[test]
    fn cquery_rule_reaches_the_repository_node_through_a_canonical_input() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let mut options = hash_options(workspace.path());
        options.bazel.use_cquery = true;
        let targets = |lock_hash: &str| {
            vec![
                rule_target(Rule {
                    name: "@@//src:bazel-diff".into(),
                    rule_class: "rust_binary".into(),
                    rule_input: vec![
                        "@@//src:main.rs".into(),
                        "@@rules_rs++crate+bd_crates//:anyhow-1.0.104".into(),
                    ],
                    configured_rule_input: vec![configured_input(
                        "@@rules_rs++crate+bd_crates//:anyhow-1.0.104",
                        Some("aa"),
                    )],
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//external:bd_crates".into(),
                    rule_class: "crate_repository".into(),
                    attribute: vec![Attribute {
                        name: "_bazel_diff_local_inputs_hash".into(),
                        r#type: attribute::Discriminator::String,
                        string_value: Some(lock_hash.to_owned()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            ]
        };
        let hash = |lock_hash: &str| {
            hash_targets_with_environment(
                &options,
                targets(lock_hash),
                PreparedRules::default(),
                ExternalRepoResolver {
                    workspace: options.bazel.workspace.clone(),
                    bazel: options.bazel.bazel.clone(),
                    output_base: output_base.clone(),
                    repo_mapping: Arc::new(OnceLock::from(HashMap::from([(
                        "bd_crates".to_owned(),
                        "rules_rs++crate+bd_crates".to_owned(),
                    )]))),
                    ..Default::default()
                },
                Some(r#"{"name":"root"}"#.to_owned()),
                None,
                None,
            )
            .unwrap()
        };
        let before = hash("lock-v1");
        assert_eq!(
            before.dep_edges["@@//src:bazel-diff"],
            ["//external:bd_crates"]
        );
        let after = hash("lock-v2");
        assert_ne!(
            before.hashes["@@//src:bazel-diff"].hash, after.hashes["@@//src:bazel-diff"].hash,
            "the lock file change must reach the consumer in cquery mode"
        );
    }

    // Hub-and-spoke external repos (e.g. rules_python's `@pip` hub with one `@pip_<pkg>` spoke
    // repo per package): a spoke label shares the hub name as a string prefix but is a different
    // repo, so marking the hub fine-grained must not stop spoke inputs from being rewritten to
    // their `//external:<spoke>` synthetic target -- that target is the only node whose hash flips
    // when the spoke's pinned version changes.
    #[test]
    fn fine_grained_repo_name_does_not_prefix_match_spoke_repos() {
        let fine_grained = BTreeSet::from(["@pip".to_owned()]);
        assert_eq!(
            transform_external_input("@pip_numpy//:lib", &fine_grained, &HashMap::new()),
            "//external:pip_numpy"
        );
        assert_eq!(
            transform_external_input("@pip//numpy:pkg", &fine_grained, &HashMap::new()),
            "@pip//numpy:pkg"
        );

        let rule = Rule {
            name: "@pip//numpy:pkg".into(),
            rule_class: "alias".into(),
            rule_input: vec!["@pip_numpy//:lib".into(), "@pip//numpy:other".into()],
            ..Default::default()
        };
        // The spoke input keeps its raw label and gains the seed; the hub-internal input stays raw
        // because the hub itself is fine-grained.
        assert_eq!(
            rule_inputs(&rule, false, &fine_grained, &HashMap::new()),
            [
                "//external:pip_numpy",
                "@pip//numpy:other",
                "@pip_numpy//:lib"
            ]
        );
    }

    #[test]
    fn absolute_external_instantiation_frames_are_not_main_repo_inputs() {
        let frames = [
            "tools/local.bzl:1:1: local",
            "/tmp/bazel-output/external/rules_java+/java/java_library.bzl:27:18: java_library",
        ];
        let paths = frames
            .iter()
            .filter_map(|frame| frame.split(':').next())
            .filter(|path| {
                (path.ends_with(".bzl") || path.ends_with(".scl"))
                    && !Path::new(path).is_absolute()
                    && !path.starts_with("external/")
                    && !path.starts_with('@')
                    && !path.starts_with("../")
            })
            .collect::<Vec<_>>();
        assert_eq!(paths, ["tools/local.bzl"]);
    }

    #[test]
    fn seed_files_are_resolved_from_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("seed.txt"), "seed contents").unwrap();

        let actual = hash_seed_files(
            workspace.path(),
            &BTreeSet::from([PathBuf::from("seed.txt")]),
        )
        .unwrap();

        let expected: DigestBytes = Sha256::digest(b"seed contents").into();
        assert_eq!(actual, expected);
    }

    #[test]
    fn digest_builder_tracks_direct_transitive_and_dependencies() {
        let mut tracked = TargetDigestBuilder::new(true, false);
        tracked.direct(b"direct");
        tracked.transitive("//dep:a", || panic!("no recipe to record"), b"dependency");
        let (tracked, recipe) = tracked.finish();
        assert_eq!(tracked.deps.unwrap().as_slice(), ["//dep:a"]);
        assert_ne!(tracked.direct, tracked.overall);
        assert!(recipe.is_none());

        let mut untracked = TargetDigestBuilder::new(false, true);
        untracked.direct(b"direct");
        untracked.source("//pkg:src", b"source");
        untracked.transitive("//dep:a.out", || "//dep:a".to_owned(), b"dependency");
        let (untracked, recipe) = untracked.finish();
        assert!(untracked.deps.is_none());
        let recipe = recipe.unwrap();
        assert_eq!(recipe.sources(), ["//pkg:src"]);
        assert_eq!(recipe.deps(), ["//dep:a"]);
        assert_eq!(
            recipe.static_digest().unwrap(),
            <[u8; 32]>::from(Sha256::digest(b"direct"))
        );
        assert_eq!(crate::model::Digest::from([0; 32]).to_string().len(), 64);
    }

    #[test]
    fn source_helpers_cover_labels_permissions_and_missing_files() {
        assert!(is_main_repo("//pkg:file"));
        assert!(is_main_repo("@//pkg:file"));
        assert!(is_main_repo("@@//pkg:file"));
        assert!(!is_main_repo("@repo//pkg:file"));
        assert_eq!(
            main_repo_path("//pkg:file").unwrap(),
            PathBuf::from("pkg/file")
        );
        assert_eq!(main_repo_path("//:root").unwrap(), PathBuf::from("root"));
        assert!(main_repo_path("not-a-label").is_none());
        assert_eq!(label_package("//pkg:file"), "//pkg");
        assert_eq!(label_package("//pkg"), "//pkg");
        assert!(!owner_executable(Path::new("/definitely/missing/file")));
    }

    #[test]
    fn file_hashing_reuses_its_buffer_across_files_of_any_size() {
        let directory = tempfile::tempdir().unwrap();
        let large: Vec<u8> = (0..FILE_HASH_BUFFER_SIZE * 2 + 7)
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect();
        let cases: [&[u8]; 4] = [&large, b"short", b"", &large[..FILE_HASH_BUFFER_SIZE]];
        for (index, content) in cases.into_iter().enumerate() {
            let path = directory.path().join(format!("file{index}"));
            fs::write(&path, content).unwrap();
            let mut hasher = Sha256::new();
            hash_file_into(&mut hasher, &path).unwrap();
            assert_eq!(
                <[u8; 32]>::from(hasher.finalize()),
                <[u8; 32]>::from(Sha256::digest(content)),
                "file {index}"
            );
        }
        let mut hasher = Sha256::new();
        assert!(hash_file_into(&mut hasher, &directory.path().join("missing")).is_err());
    }

    #[test]
    fn tags_visibility_and_external_inputs_are_normalized() {
        let rule = Rule {
            attribute: vec![
                string_list_attribute("tags", &["manual", "always"]),
                string_list_attribute(
                    "visibility",
                    &[
                        "//visibility:public",
                        "//pkg:friends",
                        "//pkg:friends",
                        "//pkg:__pkg__",
                        "//other:clients",
                    ],
                ),
            ],
            ..Default::default()
        };
        assert_eq!(rule_tags(&rule), HashSet::from(["manual", "always"]));
        assert_eq!(
            visibility_package_groups(&rule),
            ["//other:clients", "//pkg:friends"]
        );
        assert!(rule_tags(&Rule::default()).is_empty());
        assert!(visibility_package_groups(&Rule::default()).is_empty());

        let fine_grained = BTreeSet::from(["@repo".to_owned()]);
        assert_eq!(
            transform_external_input("@repo//pkg:file", &fine_grained, &HashMap::new()),
            "@repo//pkg:file"
        );
        assert_eq!(
            transform_external_input("@other//pkg:file", &fine_grained, &HashMap::new()),
            "//external:other"
        );
        assert_eq!(
            transform_external_input("@@other+1.0//pkg:file", &fine_grained, &HashMap::new()),
            "//external:other+1.0"
        );
        assert_eq!(
            transform_external_input("@//pkg:file", &fine_grained, &HashMap::new()),
            "@//pkg:file"
        );
    }

    #[test]
    fn source_seed_and_attribute_hashing_are_sensitive_to_inputs() {
        let first = SourceTarget {
            name: "//pkg:a".into(),
            subincludes: vec!["//tools:a.bzl".into()],
        };
        let second = SourceTarget {
            name: "//pkg:b".into(),
            subincludes: vec!["//tools:a.bzl".into()],
        };
        assert_ne!(source_seed(&first), source_seed(&second));

        let attribute = Attribute {
            name: "cmd".into(),
            r#type: attribute::Discriminator::String,
            string_value: Some("echo hi".into()),
            ..Default::default()
        };
        let mut included = Sha256::new();
        hash_attribute(
            &attribute,
            &HashSet::new(),
            false,
            None,
            &mut SizeCache::new(),
            &mut included,
        );
        let mut ignored = Sha256::new();
        hash_attribute(
            &attribute,
            &HashSet::from(["cmd".to_owned()]),
            false,
            None,
            &mut SizeCache::new(),
            &mut ignored,
        );
        assert_ne!(included.finalize().to_vec(), ignored.finalize().to_vec());
    }

    #[test]
    fn generated_alias_keeps_the_shared_rules_dependencies() {
        let workspace = tempfile::tempdir().unwrap();
        let rule = |name: &str, inputs: &[&str]| {
            rule_target(Rule {
                name: name.into(),
                rule_class: "genrule".into(),
                rule_input: inputs.iter().map(|input| (*input).to_owned()).collect(),
                ..Default::default()
            })
        };
        // Raw targets can list a rule under a generated file's label. Both rule outputs
        // then read the generating rule's cached digest, including its edge list.
        let data = hash_targets_for_test(
            &hash_options(workspace.path()),
            vec![
                rule("//:a", &["//:dep"]),
                rule("//:dep", &[]),
                rule("//:b", &[]),
                generated_target("//:b", "//:a"),
            ],
            workspace.path(),
        )
        .unwrap();
        assert_eq!(data.dep_edges["//:a"], ["//:dep"]);
        assert_eq!(data.dep_edges["//:b"], ["//:dep", "//:a"]);
    }

    #[test]
    fn a_verified_source_replaces_only_its_own_repository_operand() {
        let mut labels = Labels {
            ids: HashMap::new(),
            slots: Vec::new(),
            ordinary_inputs: HashMap::new(),
        };
        let mut targets = Vec::new();
        let file = "@@ext++files+data//:value.txt";
        let other = "@@ext++files+data//:other";
        let repository = "//external:ext++files+data";
        let group = Arc::new(RepositoryInputGroup {
            extension: "ext++files".into(),
            labels: vec!["//external:ext++files+sibling".into()],
        });
        for (name, inputs, shared_inputs) in [
            (repository, vec![], Some(group)),
            ("@hub//:file", vec![file], None),
            ("@hub//:mixed", vec![file, other], None),
            ("@hub//:unobserved", vec![other], None),
        ] {
            targets.push(HashTarget::Rule(name.into()));
            let rule = Rule {
                name: name.into(),
                rule_input: inputs.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            };
            labels.slot(name.into()).rule = Some(Rc::new(RuleNode::new(
                rule,
                PreparedRule {
                    definition_digest: [1; 32],
                    repository_inputs: shared_inputs.map(RepositoryInputs::WithSiblings),
                    loading_inputs: Vec::new(),
                },
            )));
        }
        let aliases = [
            ("@hub//:file", file),
            ("@hub//:mixed", file),
            ("@hub//:unobserved", other),
        ]
        .into_iter()
        .map(|(name, input)| {
            (
                name.to_owned(),
                AliasSource {
                    label: input.to_owned(),
                    location: input.to_owned(),
                    visibility: vec!["//visibility:public".into()],
                },
            )
        })
        .collect();
        let fine = BTreeSet::from(["@hub".to_owned()]);
        let mapping = HashMap::new();
        let observed = HashSet::from([file.to_owned()]);
        let unobserved = labels
            .get("@hub//:unobserved")
            .unwrap()
            .rule
            .as_ref()
            .unwrap();
        let unobserved_inputs = rule_inputs(&unobserved.rule, false, &fine, &mapping)
            .into_iter()
            .map(Cow::into_owned)
            .collect::<Vec<_>>();
        let unobserved_definition = unobserved.prepared.definition_digest;
        let qualified = labels.bind_alias_sources(&aliases, &observed, &fine, &mapping);
        let views = labels.repository_views(&qualified, &fine, &mapping, &mut targets);
        let definition = views[&labels.ids["@hub//:file"]][file].to_string();
        labels.prepare_inputs(&fine, &mapping, &views, &BTreeMap::new());
        let node = |name| labels.get(name).unwrap().rule.as_ref().unwrap();
        assert_eq!(
            node("@hub//:file").rule.rule_input,
            [definition.as_str(), file]
        );
        assert_eq!(
            node("@hub//:mixed").rule.rule_input,
            [definition.as_str(), repository, other, file]
        );
        assert_eq!(node("@hub//:unobserved").rule.rule_input, unobserved_inputs);
        assert!(node(repository)
            .prepared
            .repository_inputs
            .as_ref()
            .and_then(RepositoryInputs::siblings)
            .is_some());
        assert!(node(&definition).prepared.repository_inputs.is_none());
        assert_eq!(
            node(repository).prepared.definition_digest,
            node(&definition).prepared.definition_digest
        );
        assert_eq!(
            node("@hub//:unobserved").prepared.definition_digest,
            unobserved_definition
        );
        assert_ne!(node("@hub//:file").prepared.definition_digest, [1; 32]);
    }

    // The external product verifies Bazel's rows and physical files. This checks
    // the graph projection from those accepted observations.
    #[test]
    fn filegroup_projection_requires_complete_parent_inputs() {
        let file = "@@ext++files+data//:value.txt";
        let nested = "@@ext++files+data//:nested";
        let group = "@@ext++files+data//:group";
        let unobserved = "@@ext++files+data//:unobserved";
        let setup = "@bazel_tools//tools/genrule:genrule-setup.sh";
        let opaque = "//:opaque";
        let repository = "//external:ext++files+data";
        let label_list = |name: &str, values: &[&str]| Attribute {
            name: name.into(),
            r#type: AttributeKind::LabelList,
            string_list_value: values.iter().map(|value| (*value).into()).collect(),
            ..Default::default()
        };
        let filegroups = [
            (nested, vec![file]),
            (group, vec![nested]),
            (unobserved, vec!["@@ext++files+data//:missing.txt"]),
        ]
        .into_iter()
        .map(|(name, inputs)| {
            (
                name.to_owned(),
                Rule {
                    name: name.into(),
                    rule_class: "filegroup".into(),
                    rule_class_key: Some("filegroup".into()),
                    attribute: vec![label_list("srcs", &inputs)],
                    rule_input: inputs.into_iter().map(str::to_owned).collect(),
                    ..Default::default()
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
        let parents = [
            ("//:complete", group, vec![group, setup], vec![]),
            (
                "//:opaque_parent",
                group,
                vec![group, setup, opaque],
                vec![opaque],
            ),
            (
                "//:filtered",
                group,
                vec![group, setup, opaque],
                vec![opaque],
            ),
            ("//:unobserved", unobserved, vec![unobserved, setup], vec![]),
        ]
        .into_iter()
        .map(|(name, forwarded, inputs, tools)| {
            (
                name.to_owned(),
                Rule {
                    name: name.into(),
                    rule_class: "genrule".into(),
                    rule_class_key: Some("genrule".into()),
                    attribute: vec![
                        label_list("toolchains", &[]),
                        label_list("srcs", &[forwarded]),
                        label_list("tools", &tools),
                    ],
                    rule_input: inputs.into_iter().map(str::to_owned).collect(),
                    ..Default::default()
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
        let mut labels = Labels {
            ids: HashMap::new(),
            slots: Vec::new(),
            ordinary_inputs: HashMap::new(),
        };
        let mut targets = Vec::new();
        let ignored = HashSet::new();
        let mut install = |rule: Rule, repository_inputs| {
            let name = rule.name.clone();
            let prepared = PreparedRule {
                definition_digest: rule_definition_digest(&rule, &ignored),
                repository_inputs,
                loading_inputs: Vec::new(),
            };
            labels.slot(name.clone()).rule = Some(Rc::new(RuleNode::new(rule, prepared)));
            targets.push(HashTarget::Rule(name));
        };
        install(
            Rule {
                name: repository.into(),
                ..Default::default()
            },
            Some(RepositoryInputs::WithSiblings(Arc::new(
                RepositoryInputGroup {
                    extension: "ext++files".into(),
                    labels: vec!["//external:ext++files+sibling".into()],
                },
            ))),
        );
        for rule in filegroups.values().chain(parents.values()) {
            let mut ordinary = rule.clone();
            if ordinary.name == "//:filtered" {
                ordinary.rule_input.retain(|input| input == group);
            }
            if ordinary.rule_class == "genrule" {
                ordinary.rule_class_key = None;
            }
            install(ordinary, None);
        }
        install(
            Rule {
                name: opaque.into(),
                rule_class: "custom".into(),
                ..Default::default()
            },
            None,
        );
        for name in [file, setup] {
            let _ = labels.slot(name.into());
        }
        let witnesses = [file, setup].map(|label| AliasSource {
            label: label.into(),
            location: label.into(),
            visibility: vec!["//visibility:public".into()],
        });
        let sources = witnesses
            .iter()
            .map(|source| (source.label.as_str(), Some(source)))
            .collect();
        let observed = HashSet::from([file.into(), setup.into()]);
        let fine = BTreeSet::from(["@hub".to_owned()]);
        let mapping = HashMap::new();
        let names = [
            nested,
            group,
            "//:complete",
            "//:opaque_parent",
            "//:filtered",
            "//:unobserved",
        ];
        let original = names
            .into_iter()
            .map(|name| {
                let rule = &labels.get(name).unwrap().rule.as_ref().unwrap().rule;
                let inputs = rule_inputs(rule, false, &fine, &mapping)
                    .into_iter()
                    .map(Cow::into_owned)
                    .collect::<BTreeSet<_>>();
                assert!(inputs.contains(repository));
                (name, inputs)
            })
            .collect::<BTreeMap<_, _>>();
        let mut qualified = QualifiedInputs::new();
        let filegroups = filegroups
            .into_iter()
            .map(|(name, rule)| (name, FilegroupWitness::new(rule)))
            .collect();
        let parents = parents
            .into_iter()
            .map(|(name, rule)| (name, FilegroupWitness::new(rule)))
            .collect();
        labels.bind_filegroup_inputs(
            &filegroups,
            &parents,
            &sources,
            &observed,
            &ignored,
            &mut qualified,
        );
        let views = labels.repository_views(&qualified, &fine, &mapping, &mut targets);
        labels.prepare_inputs(&fine, &mapping, &views, &BTreeMap::new());
        let definition = repository_definition_label(repository);
        for name in names {
            let mut expected = original[name].clone();
            if [nested, group, "//:complete"].contains(&name) {
                expected.remove(repository);
                expected.insert(definition.clone());
            }
            let actual = labels
                .get(name)
                .unwrap()
                .rule
                .as_ref()
                .unwrap()
                .rule
                .rule_input
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            assert_eq!(actual, expected, "{name}");
        }
    }

    #[test]
    fn an_occupied_definition_name_keeps_the_original_repository() {
        let repository = "//external:ext++files+data";
        let file = "@@ext++files+data//:value.txt";
        let definition = repository_definition_label(repository);
        let mut labels = Labels {
            ids: HashMap::new(),
            slots: Vec::new(),
            ordinary_inputs: HashMap::new(),
        };
        let group = Arc::new(RepositoryInputGroup {
            extension: "ext++files".into(),
            labels: vec!["//external:ext++files+sibling".into()],
        });
        for (name, inputs, shared_inputs) in [
            (repository, vec![], Some(group)),
            ("@hub//:file", vec![file], None),
        ] {
            labels.slot(name.into()).rule = Some(Rc::new(RuleNode::new(
                Rule {
                    name: name.into(),
                    rule_input: inputs.into_iter().map(str::to_owned).collect(),
                    ..Default::default()
                },
                PreparedRule {
                    definition_digest: [1; 32],
                    repository_inputs: shared_inputs.map(RepositoryInputs::WithSiblings),
                    loading_inputs: Vec::new(),
                },
            )));
        }
        let aliases = HashMap::from([(
            "@hub//:file".into(),
            AliasSource {
                label: file.into(),
                location: file.into(),
                visibility: vec!["//visibility:public".into()],
            },
        )]);
        let mut targets = vec![HashTarget::Generated {
            name: definition,
            generating_rule: "//:generator".into(),
        }];
        let observed = HashSet::from([file.to_owned()]);
        let fine = BTreeSet::from(["@hub".to_owned()]);
        let mapping = HashMap::new();
        let qualified = labels.bind_alias_sources(&aliases, &observed, &fine, &mapping);
        let views = labels.repository_views(&qualified, &fine, &mapping, &mut targets);
        assert!(views.is_empty());
        labels.prepare_inputs(&fine, &mapping, &views, &BTreeMap::new());
        let repository = labels.get(repository).unwrap().rule.as_ref().unwrap();
        assert!(repository
            .prepared
            .repository_inputs
            .as_ref()
            .and_then(RepositoryInputs::siblings)
            .is_some());
        assert_eq!(
            labels
                .get("@hub//:file")
                .unwrap()
                .rule
                .as_ref()
                .unwrap()
                .rule
                .rule_input,
            ["//external:ext++files+data", file]
        );
    }

    #[test]
    fn repository_views_require_a_complete_ordinary_module_path() {
        let root = "//external:root";
        let child = "//external:child";
        let leaf = "//external:leaf";
        let sibling = "//external:sibling";
        let file = "@@root+//:value.txt";
        let other = "@@root+//:other";
        let mut stable_qualified = None;
        for (leaf_complete, cycle, has_sibling) in [
            (true, false, false),
            (true, false, true),
            (false, false, true),
            (true, true, true),
        ] {
            let mut labels = Labels {
                ids: HashMap::new(),
                slots: Vec::new(),
                ordinary_inputs: HashMap::new(),
            };
            let mut targets = Vec::new();
            let child_input = if cycle { root } else { leaf };
            let mut child_inputs = vec![child_input];
            if has_sibling {
                child_inputs.push(sibling);
            }
            for (name, inputs, ordinary) in [
                (root, vec![child], Some(vec![child])),
                (child, child_inputs.clone(), Some(vec![child_input])),
                (leaf, vec![], leaf_complete.then(Vec::new)),
                (sibling, vec![], Some(vec![])),
            ] {
                targets.push(HashTarget::Rule(name.into()));
                labels.slot(name.into()).rule = Some(Rc::new(RuleNode::new(
                    Rule {
                        name: name.into(),
                        rule_input: inputs.into_iter().map(str::to_owned).collect(),
                        ..Default::default()
                    },
                    PreparedRule {
                        definition_digest: Sha256::digest(name.as_bytes()).into(),
                        repository_inputs: None,
                        loading_inputs: Vec::new(),
                    },
                )));
                if let Some(inputs) = ordinary {
                    labels.ordinary_inputs.insert(
                        labels.ids[name],
                        inputs.into_iter().map(str::to_owned).collect(),
                    );
                }
            }
            for (name, input) in [("@hub//:file", file), ("@hub//:unqualified", other)] {
                targets.push(HashTarget::Rule(name.into()));
                labels.slot(name.into()).rule = Some(Rc::new(RuleNode::new(
                    Rule {
                        name: name.into(),
                        rule_input: vec![input.into()],
                        ..Default::default()
                    },
                    PreparedRule {
                        definition_digest: [1; 32],
                        repository_inputs: None,
                        loading_inputs: Vec::new(),
                    },
                )));
            }
            let fine = BTreeSet::from(["@hub".to_owned()]);
            let mapping = HashMap::from([("root+".to_owned(), "root".to_owned())]);
            let qualified =
                QualifiedInputs::from([(labels.ids["@hub//:file"], BTreeSet::from([file]))]);
            let views = labels.repository_views(&qualified, &fine, &mapping, &mut targets);
            labels.prepare_inputs(&fine, &mapping, &views, &BTreeMap::new());
            let inputs = |name: &str| {
                &labels
                    .get(name)
                    .unwrap()
                    .rule
                    .as_ref()
                    .unwrap()
                    .rule
                    .rule_input
            };
            assert_eq!(inputs(root), &[child]);
            assert_eq!(inputs(child), &child_inputs);
            assert_eq!(inputs("@hub//:unqualified"), &[root, other]);
            if leaf_complete && !cycle {
                let root_view = repository_definition_label(root);
                let child_view = repository_definition_label(child);
                let leaf_view = repository_definition_label(leaf);
                assert_eq!(inputs("@hub//:file"), &[root_view.as_str(), file]);
                assert_eq!(inputs(&root_view), std::slice::from_ref(&child_view));
                assert_eq!(inputs(&child_view), std::slice::from_ref(&leaf_view));
                assert!(inputs(&leaf_view).is_empty());
                assert!(labels.get(&repository_definition_label(sibling)).is_none());
                let state = (
                    inputs("@hub//:file").clone(),
                    labels
                        .get("@hub//:file")
                        .unwrap()
                        .rule
                        .as_ref()
                        .unwrap()
                        .prepared
                        .definition_digest,
                );
                if let Some(prior) = &stable_qualified {
                    assert_eq!(&state, prior);
                } else {
                    stable_qualified = Some(state);
                }
            } else {
                assert!(views.is_empty());
                assert_eq!(inputs("@hub//:file"), &[root, file]);
                assert!(labels.get(&repository_definition_label(root)).is_none());
            }
        }
    }

    #[test]
    fn preparing_apparent_inputs_uses_mapping_only_when_the_rule_needs_it() {
        let mut labels = Labels {
            ids: HashMap::new(),
            slots: Vec::new(),
            ordinary_inputs: HashMap::new(),
        };
        let fine = BTreeSet::from(["@canonical".to_owned()]);
        let canonical = HashMap::from([("canonical".to_owned(), "apparent".to_owned())]);
        let mut reference = HashMap::new();
        let empty = HashMap::new();
        for (name, extras) in [
            ("//:plain", vec![]),
            ("//:mapped", vec!["@@canonical//:trigger".into()]),
        ] {
            let mut rule = Rule {
                name: name.to_owned(),
                rule_input: vec!["@apparent//:x".into()],
                ..Default::default()
            };
            rule.rule_input.extend(extras);
            let mapping = if rule
                .rule_input
                .iter()
                .any(|input| is_canonical_external_label(input))
            {
                &canonical
            } else {
                &empty
            };
            reference.insert(
                name,
                rule_inputs(&rule, false, &fine, mapping)
                    .into_iter()
                    .map(Cow::into_owned)
                    .collect::<Vec<_>>(),
            );
            let prepared = PreparedRule {
                definition_digest: prehash_rule(&mut rule, &HashSet::new()),
                repository_inputs: None,
                loading_inputs: Vec::new(),
            };
            labels.slot(name.to_owned()).rule = Some(Rc::new(RuleNode::new(rule, prepared)));
        }
        labels.prepare_inputs(
            &fine,
            &canonical,
            &RepositoryViews::default(),
            &BTreeMap::new(),
        );
        let inputs = |name| {
            &labels
                .get(name)
                .unwrap()
                .rule
                .as_ref()
                .unwrap()
                .rule
                .rule_input
        };
        for (name, expected) in reference {
            assert_eq!(inputs(name), &expected);
        }
        assert!(inputs("//:plain")
            .iter()
            .any(|value| value == "//external:apparent"));
        assert!(!inputs("//:mapped")
            .iter()
            .any(|value| value == "//external:apparent"));
    }

    #[test]
    fn overwritten_canonical_key_reads_completed_original() {
        let workspace = tempfile::tempdir().unwrap();
        let rule = |name: &str, input: Option<&str>| {
            rule_target(Rule {
                name: name.into(),
                rule_class: "genrule".into(),
                rule_input: input.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            })
        };
        let rows = vec![
            rule("//:a", Some("//:b_early")),
            rule("//:m", None),
            rule("//:x", Some("//:m")),
            rule("//:z", None),
            generated_target("//:b_early", "//:m"),
        ];
        let options = hash_options(workspace.path());
        let base =
            hash_with_and_without_input_slots(&options, rows.clone(), workspace.path()).unwrap();
        let mut overlapped = rows;
        overlapped.push(generated_target("//:m", "//:z"));
        let actual =
            hash_with_and_without_input_slots(&options, overlapped, workspace.path()).unwrap();
        assert_eq!(actual.hashes["//:x"].hash, base.hashes["//:x"].hash);
        assert_eq!(actual.dep_edges["//:x"], ["//:m"]);
    }

    #[test]
    fn a_reader_keeps_the_source_promoted_by_another_rules_self_input() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        fs::write(workspace.path().join("b"), b"source").unwrap();
        let targets = ["//:a", "//:b", "//:c"]
            .into_iter()
            .map(|name| {
                rule_target(Rule {
                    name: name.into(),
                    rule_class: "filegroup".into(),
                    rule_input: vec!["//:b".into()],
                    ..Default::default()
                })
            })
            .collect();
        let result = hash_with_and_without_input_slots(
            &hash_options(workspace.path()),
            targets,
            &output_base,
        )
        .unwrap();
        // a resolves b as a rule and recurses. b sees its own physical file, so c sees the source.
        assert_eq!(result.dep_edges["//:a"], ["//:b"]);
        assert!(result.dep_edges["//:b"].is_empty());
        assert!(result.dep_edges["//:c"].is_empty());
    }

    #[test]
    fn partial_recipe_records_producer_of_generated_input() {
        let workspace = tempfile::tempdir().unwrap();
        let rule = |name: &str, input: &str| {
            rule_target(Rule {
                name: name.into(),
                rule_class: "genrule".into(),
                rule_input: vec![input.into()],
                ..Default::default()
            })
        };
        let targets = vec![
            source_target("//:src", &[]),
            rule("//:producer", "//:src"),
            generated_target("//:out", "//:producer"),
            rule("//:consumer", "//:out"),
        ];
        let full = |tree: &TreeIndex| {
            let mut options = hash_options(workspace.path());
            options.partial_tree = Some(Arc::new(tree.clone()));
            hash_targets_for_test(&options, targets.clone(), workspace.path()).unwrap()
        };
        let before = full(&TreeIndex::parse_ls_tree(b"100644 blob a\tsrc\0"));
        assert_eq!(before.dep_edges["//:consumer"], ["//:out"]);
        let recipes = before.partial.as_ref().unwrap();
        assert_eq!(recipes.rules["//:consumer"].deps(), ["//:producer"]);

        let edited_tree = TreeIndex::parse_ls_tree(b"100644 blob b\tsrc\0");
        let derived = partial::derive(&before, &edited_tree).unwrap();
        let rebuilt = full(&edited_tree);
        assert_ne!(
            before.hashes["//:consumer"].hash,
            derived.hashes["//:consumer"].hash
        );
        assert_eq!(derived.hashes, rebuilt.hashes);
        assert_eq!(derived.dep_edges, rebuilt.dep_edges);
    }

    /// A fine-grained external source is not in the git tree, so the full generation records
    /// the digest it read from the output base and a derivation reuses it: derived and full
    /// entries stay identical, and a full generation still sees an edit to the external file.
    #[test]
    fn partial_recipe_records_fine_grained_external_sources() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        let repo_root = output_base
            .join("external")
            .join("rules_jvm_external++maven+maven");
        fs::create_dir_all(&repo_root).unwrap();
        let jar = repo_root.join("guava.jar");
        fs::write(&jar, "first").unwrap();
        let external = "@maven//:guava.jar";
        let targets = vec![
            source_target("//:src", &[]),
            source_target(external, &[]),
            rule_target(Rule {
                name: "//:consumer".into(),
                rule_class: "genrule".into(),
                rule_input: vec!["//:src".into(), external.into()],
                ..Default::default()
            }),
        ];
        let full = |tree: &TreeIndex| {
            let mut options = hash_options(workspace.path());
            options
                .bazel
                .fine_grained_external_repos
                .insert("@maven".into());
            options.partial_tree = Some(Arc::new(tree.clone()));
            let resolver = ExternalRepoResolver {
                workspace: workspace.path().to_path_buf(),
                bazel: PathBuf::from("bazel"),
                output_base: output_base.clone(),
                repo_mapping: Arc::new(OnceLock::from(HashMap::from([(
                    "maven".to_owned(),
                    "rules_jvm_external++maven+maven".to_owned(),
                )]))),
                ..Default::default()
            };
            hash_targets_with_environment(
                &options,
                targets.clone(),
                PreparedRules::default(),
                resolver,
                Some(r#"{"name":"root"}"#.to_owned()),
                None,
                None,
            )
            .unwrap()
        };
        let tree = TreeIndex::parse_ls_tree(b"100644 blob a\tsrc\0");
        let before = full(&tree);
        let recipes = before.partial.as_ref().unwrap();
        assert_eq!(
            recipes.external_sources.keys().collect::<Vec<_>>(),
            [external]
        );

        let edited_tree = TreeIndex::parse_ls_tree(b"100644 blob b\tsrc\0");
        let derived = partial::derive(&before, &edited_tree).unwrap();
        let rebuilt = full(&edited_tree);
        assert_eq!(derived.hashes, rebuilt.hashes);
        assert_eq!(derived.partial, rebuilt.partial);
        assert_eq!(derived.hashes[external], before.hashes[external]);

        fs::write(&jar, "second").unwrap();
        let changed = full(&tree);
        assert_ne!(before.hashes[external].hash, changed.hashes[external].hash);
        assert_ne!(
            before.hashes["//:consumer"].hash,
            changed.hashes["//:consumer"].hash
        );
    }

    #[cfg(unix)]
    #[test]
    fn hashes_rules_sources_generated_files_and_visibility_groups() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        fs::create_dir_all(workspace.path().join("pkg")).unwrap();
        fs::create_dir_all(workspace.path().join("tools")).unwrap();
        fs::write(workspace.path().join("pkg/data.txt"), "data").unwrap();
        fs::write(workspace.path().join("tools/defs.bzl"), "def macro(): pass").unwrap();
        fs::write(workspace.path().join("seed.txt"), "seed").unwrap();
        let mut options = hash_options(workspace.path());
        options.seed_filepaths.insert(PathBuf::from("seed.txt"));

        let group = Rule {
            name: "//pkg:friends".into(),
            rule_class: "package_group".into(),
            attribute: vec![string_list_attribute("packages", &["//client/..."])],
            ..Default::default()
        };
        let dependency = Rule {
            name: "//pkg:dep".into(),
            rule_class: "sh_library".into(),
            rule_input: vec!["//pkg:data.txt".into()],
            ..Default::default()
        };
        let top = Rule {
            name: "//pkg:top".into(),
            rule_class: "genrule".into(),
            attribute: vec![
                string_list_attribute("tags", &["manual"]),
                string_list_attribute("visibility", &["//pkg:friends"]),
            ],
            rule_input: vec![
                "//pkg:dep".into(),
                "//pkg:data.txt".into(),
                "@opaque//lib:file".into(),
            ],
            instantiation_stack: vec!["tools/defs.bzl:1:1: macro".into()],
            ..Default::default()
        };
        let data = hash_targets_for_test(
            &options,
            vec![
                source_target("//pkg:data.txt", &["//tools:defs.bzl"]),
                rule_target(group),
                rule_target(dependency),
                rule_target(top),
                generated_target("//pkg:out.txt", "//pkg:top"),
            ],
            &output_base,
        )
        .unwrap();

        assert_eq!(data.hashes.len(), 5);
        assert_eq!(data.hashes["//pkg:data.txt"].kind, "SourceFile");
        assert_eq!(data.hashes["//pkg:top"].kind, "Rule");
        assert_eq!(data.hashes["//pkg:out.txt"].kind, "GeneratedFile");
        assert!(data.dep_edges["//pkg:top"].contains(&"//pkg:dep".to_owned()));
        assert_eq!(data.dep_edges["//pkg:out.txt"], ["//pkg:top"]);
        assert_eq!(
            data.module_graph_json.as_deref(),
            Some(r#"{"name":"root"}"#)
        );

        fs::write(workspace.path().join("pkg/data.txt"), "changed").unwrap();
        let changed = hash_targets_for_test(
            &options,
            vec![
                source_target("//pkg:data.txt", &["//tools:defs.bzl"]),
                rule_target(Rule {
                    name: "//pkg:dep".into(),
                    rule_class: "sh_library".into(),
                    rule_input: vec!["//pkg:data.txt".into()],
                    ..Default::default()
                }),
            ],
            &output_base,
        )
        .unwrap();
        assert_ne!(
            data.hashes["//pkg:data.txt"].hash,
            changed.hashes["//pkg:data.txt"].hash
        );
    }

    #[cfg(unix)]
    #[test]
    fn package_bzl_seed_content_hashes_and_modified_filter_affect_sources() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        fs::create_dir_all(workspace.path().join("pkg")).unwrap();
        fs::create_dir_all(workspace.path().join("tools")).unwrap();
        fs::write(workspace.path().join("pkg/data.txt"), "actual").unwrap();
        fs::write(workspace.path().join("tools/defs.bzl"), "v1").unwrap();
        let mut options = hash_options(workspace.path());
        options.content_hashes = Some(BTreeMap::from([(
            "pkg/data.txt".into(),
            "precomputed".into(),
        )]));
        options.modified_filepaths = BTreeSet::from([PathBuf::from("other.txt")]);
        let targets = vec![
            source_target("//pkg:data.txt", &["//tools:defs.bzl"]),
            source_target("//tools:defs.bzl", &[]),
            rule_target(Rule {
                name: "//pkg:rule".into(),
                rule_class: "sh_library".into(),
                rule_input: vec!["//pkg:data.txt".into()],
                ..Default::default()
            }),
        ];
        let first = hash_targets_for_test(&options, targets, &output_base).unwrap();

        fs::write(workspace.path().join("tools/defs.bzl"), "v2").unwrap();
        let second = hash_targets_for_test(
            &options,
            vec![
                source_target("//pkg:data.txt", &["//tools:defs.bzl"]),
                source_target("//tools:defs.bzl", &[]),
                rule_target(Rule {
                    name: "//pkg:rule".into(),
                    rule_class: "sh_library".into(),
                    rule_input: vec!["//pkg:data.txt".into()],
                    ..Default::default()
                }),
            ],
            &output_base,
        )
        .unwrap();
        assert_eq!(
            first.hashes["//pkg:rule"].hash,
            second.hashes["//pkg:rule"].hash
        );

        options.modified_filepaths = BTreeSet::from([PathBuf::from("tools/defs.bzl")]);
        let tracked = hash_targets_for_test(
            &options,
            vec![
                source_target("//pkg:data.txt", &["//tools:defs.bzl"]),
                source_target("//tools:defs.bzl", &[]),
                rule_target(Rule {
                    name: "//pkg:rule".into(),
                    rule_class: "sh_library".into(),
                    rule_input: vec!["//pkg:data.txt".into()],
                    ..Default::default()
                }),
            ],
            &output_base,
        )
        .unwrap();
        assert_ne!(
            first.hashes["//pkg:rule"].hash,
            tracked.hashes["//pkg:rule"].hash
        );
    }

    #[test]
    fn shared_repository_inputs_match_ordered_traversal_through_a_cycle() {
        let workspace = tempfile::tempdir().unwrap();
        let options = hash_options(workspace.path());
        let group = Arc::new(RepositoryInputGroup {
            extension: "+tools".into(),
            labels: vec!["//external:a".into(), "//external:z".into()],
        });
        let mut targets: Vec<_> = ["a", "hub1", "hub2", "hub3", "z"]
            .into_iter()
            .map(|name| {
                let inputs = match name {
                    "z" => vec!["//external:hub1".into()],
                    "hub1" | "hub2" | "hub3" => group.labels.clone(),
                    _ => Vec::new(),
                };
                rule_target(Rule {
                    name: format!("//external:{name}"),
                    rule_class: "http_archive".into(),
                    rule_input: inputs,
                    ..Default::default()
                })
            })
            .collect();
        let expected = hash_targets_for_test(&options, targets.clone(), workspace.path()).unwrap();
        let mut prepared = PreparedRules::default();
        for target in &mut targets {
            let rule = target.rule.as_option_mut().unwrap();
            if rule.rule_input == group.labels {
                rule.rule_input.clear();
                prepared.extend([(
                    rule.name.clone(),
                    PreparedRule {
                        definition_digest: prehash_rule(rule, &options.ignored_attributes),
                        repository_inputs: Some(RepositoryInputs::WithSiblings(Arc::clone(&group))),
                        loading_inputs: Vec::new(),
                    },
                    None,
                )]);
            }
        }
        let actual = hash_targets_with_environment(
            &options,
            targets,
            prepared,
            ExternalRepoResolver::default(),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(actual.hashes, expected.hashes);
        assert_eq!(actual.dep_edges, expected.dep_edges);
    }

    #[cfg(unix)]
    #[test]
    fn hashing_reports_cycles_and_missing_generators() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let options = hash_options(workspace.path());
        let missing = hash_with_and_without_input_slots(
            &options,
            vec![generated_target("//:out", "//:missing")],
            &output_base,
        )
        .unwrap_err()
        .to_string();
        assert!(missing.contains("Unexpected generating rule"));
    }

    #[test]
    fn cycles_hash_deterministically_and_changes_propagate_through_them() {
        fn cyclic_targets(a_cmd: &str, b_cmd: &str, c_cmd: &str, leaf_cmd: &str) -> Vec<Target> {
            let attribute = |value: &str| Attribute {
                name: "cmd".into(),
                r#type: attribute::Discriminator::String,
                string_value: Some(value.into()),
                ..Default::default()
            };
            vec![
                rule_target(Rule {
                    name: "//:consumer".into(),
                    rule_class: "alias".into(),
                    rule_input: vec!["//:b".into()],
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//:a".into(),
                    rule_class: "genrule".into(),
                    rule_input: vec!["//:b".into(), "//:c".into()],
                    attribute: vec![attribute(a_cmd)],
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//:b".into(),
                    rule_class: "genrule".into(),
                    rule_input: vec!["//:a".into()],
                    attribute: vec![attribute(b_cmd)],
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//:c".into(),
                    rule_class: "genrule".into(),
                    rule_input: vec!["//:b".into(), "//:leaf".into()],
                    attribute: vec![attribute(c_cmd)],
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//:leaf".into(),
                    rule_class: "genrule".into(),
                    attribute: vec![attribute(leaf_cmd)],
                    ..Default::default()
                }),
            ]
        }
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let options = hash_options(workspace.path());

        let baseline = hash_targets_for_test(
            &options,
            cyclic_targets("a", "b", "c", "leaf"),
            &output_base,
        )
        .unwrap();
        // The query order is arbitrary; the hashes must not depend on it.
        let mut reversed = cyclic_targets("a", "b", "c", "leaf");
        reversed.reverse();
        let shuffled = hash_targets_for_test(&options, reversed, &output_base).unwrap();
        assert_eq!(baseline.hashes, shuffled.hashes);
        assert_eq!(baseline.dep_edges, shuffled.dep_edges);
        // The dependency edges inside the cycle survive for distance metrics and `explain`.
        assert_eq!(baseline.dep_edges["//:a"], ["//:b", "//:c"]);
        assert_eq!(baseline.dep_edges["//:b"], ["//:a"]);
        assert_eq!(baseline.dep_edges["//:c"], ["//:b", "//:leaf"]);
        assert_eq!(baseline.dep_edges["//:consumer"], ["//:b"]);

        // The overlapping cycles include a completed recursive child reached by another arm.
        // A change entering through any member reaches the whole component and its consumers.
        for (name, changed) in [
            ("a", cyclic_targets("a2", "b", "c", "leaf")),
            ("b", cyclic_targets("a", "b2", "c", "leaf")),
            ("c", cyclic_targets("a", "b", "c2", "leaf")),
            ("leaf", cyclic_targets("a", "b", "c", "leaf2")),
        ] {
            let hashes = hash_targets_for_test(&options, changed, &output_base)
                .unwrap()
                .hashes;
            for label in ["//:a", "//:b", "//:c", "//:consumer"] {
                assert_ne!(
                    hashes[label].hash, baseline.hashes[label].hash,
                    "{name} -> {label}"
                );
            }
            let direct_label = format!("//:{name}");
            for label in ["//:a", "//:b", "//:c", "//:consumer", "//:leaf"] {
                assert_eq!(
                    hashes[label].direct_hash != baseline.hashes[label].direct_hash,
                    label == direct_label,
                    "direct {name} -> {label}"
                );
            }
        }

        let mut untracked = options.clone();
        untracked.track_deps = false;
        for targets in [
            cyclic_targets("a", "b", "c", "leaf"),
            cyclic_targets("a", "b", "c", "leaf2"),
        ] {
            let tracked = hash_targets_for_test(&options, targets.clone(), &output_base).unwrap();
            let untracked = hash_targets_for_test(&untracked, targets, &output_base).unwrap();
            assert_eq!(untracked.hashes, tracked.hashes);
            assert!(untracked.dep_edges.is_empty());
        }
    }

    #[test]
    fn shallow_wide_cycles_propagate_outside_changes() {
        fn targets(width: usize, value: &str) -> Vec<Target> {
            let leaves = (0..width)
                .map(|index| format!("//:b{index:04}"))
                .collect::<Vec<_>>();
            let mut inputs = leaves.clone();
            inputs.push("//:outside".into());
            let mut targets = leaves
                .into_iter()
                .map(|name| {
                    rule_target(Rule {
                        name,
                        rule_class: "alias".into(),
                        rule_input: vec!["//:a_root".into()],
                        ..Default::default()
                    })
                })
                .collect::<Vec<_>>();
            targets.push(rule_target(Rule {
                name: "//:a_root".into(),
                rule_class: "genrule".into(),
                rule_input: inputs,
                ..Default::default()
            }));
            targets.push(rule_target(Rule {
                name: "//:outside".into(),
                rule_class: "genrule".into(),
                attribute: vec![Attribute {
                    name: "cmd".into(),
                    r#type: attribute::Discriminator::String,
                    string_value: Some(value.into()),
                    ..Default::default()
                }],
                ..Default::default()
            }));
            targets.push(rule_target(Rule {
                name: "//:z_consumer".into(),
                rule_class: "alias".into(),
                rule_input: vec![format!("//:b{:04}", width - 1)],
                ..Default::default()
            }));
            targets
        }

        const WIDTH: usize = 4096;
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let mut options = hash_options(workspace.path());
        options.track_deps = false;
        let before =
            hash_targets_for_test(&options, targets(WIDTH, "before"), &output_base).unwrap();
        let after = hash_targets_for_test(&options, targets(WIDTH, "after"), &output_base).unwrap();
        for label in (0..WIDTH)
            .map(|index| format!("//:b{index:04}"))
            .chain(["//:a_root".into(), "//:z_consumer".into()])
        {
            assert_ne!(
                before.hashes[&label].hash, after.hashes[&label].hash,
                "{label}"
            );
            assert_eq!(
                before.hashes[&label].direct_hash, after.hashes[&label].direct_hash,
                "{label}"
            );
        }
        assert!(before.dep_edges.is_empty());
        assert!(after.dep_edges.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn always_affected_tags_change_each_invocation() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let mut options = hash_options(workspace.path());
        options
            .always_affected_tags
            .insert("non-hermetic".to_owned());
        let target = || {
            rule_target(Rule {
                name: "//:volatile".into(),
                rule_class: "genrule".into(),
                attribute: vec![string_list_attribute("tags", &["non-hermetic"])],
                ..Default::default()
            })
        };
        let first = hash_targets_for_test(&options, vec![target()], &output_base).unwrap();
        let second = hash_targets_for_test(&options, vec![target()], &output_base).unwrap();
        assert_ne!(
            first.hashes["//:volatile"].direct_hash,
            second.hashes["//:volatile"].direct_hash
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_repo_resolver_handles_existing_repository_directories() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        let external = output_base.join("external");
        fs::create_dir_all(external.join("existing+")).unwrap();
        fs::create_dir_all(external.join("workspace_repo")).unwrap();
        let log = workspace.path().join("bazel.log");
        // No mapping at all, as in a WORKSPACE build: the directory is guessed from the
        // apparent name, with no `query` fallback for a guess that exists.
        let resolver = stub_resolver(workspace.path(), output_base, &log, "");
        assert_eq!(
            resolver.resolve("existing").unwrap(),
            external.join("existing+")
        );
        assert_eq!(
            resolver.resolve("workspace_repo").unwrap(),
            external.join("workspace_repo")
        );
        let invocations = fs::read_to_string(&log).unwrap();
        assert_eq!(
            invocations.lines().collect::<Vec<_>>(),
            ["mod dump_repo_mapping "]
        );
    }

    /// Tinder/bazel-diff#535: the root maps the apparent `dep` to a repository rule, and a
    /// module also named `dep` (reachable under another apparent name) has been fetched, so
    /// `external/dep+` exists next to `external/+_repo_rules+dep`. The mapping decides, not
    /// the directory a guess from the apparent name happens to find.
    #[cfg(unix)]
    #[test]
    fn external_repo_resolver_prefers_the_repo_mapping_over_a_same_named_module() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        let external = output_base.join("external");
        fs::create_dir_all(external.join("dep+")).unwrap();
        fs::create_dir_all(external.join("+_repo_rules+dep")).unwrap();
        let log = workspace.path().join("bazel.log");
        let resolver = stub_resolver(
            workspace.path(),
            output_base,
            &log,
            r#"{"dep": "+_repo_rules+dep", "module_dep": "dep+"}"#,
        );
        assert_eq!(
            resolver.resolve("dep").unwrap(),
            external.join("+_repo_rules+dep")
        );
        assert_eq!(
            resolver.resolve("module_dep").unwrap(),
            external.join("dep+")
        );
        // A canonical name given directly is not in the mapping and is found as-is.
        assert_eq!(resolver.resolve("dep+").unwrap(), external.join("dep+"));
        let invocations = fs::read_to_string(&log).unwrap();
        assert_eq!(
            invocations.lines().collect::<Vec<_>>(),
            ["mod dump_repo_mapping "]
        );
    }

    /// The other half of #535: a mapped repository that is not materialized yet is never
    /// substituted by a same-named module's directory. Resolution goes to `bazel query`,
    /// and when that has nothing to say either, the mapped canonical name stands.
    #[cfg(unix)]
    #[test]
    fn external_repo_resolver_never_guesses_for_a_mapped_repository() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        let external = output_base.join("external");
        fs::create_dir_all(external.join("dep+")).unwrap();
        let log = workspace.path().join("bazel.log");
        // Answers `mod dump_repo_mapping` with the mapping and `query` with nothing.
        let script = workspace.path().join("stub-bazel");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$@\" >> {log}\n\
                 [ \"$1\" = mod ] && echo '{{\"dep\": \"+_repo_rules+dep\"}}'\nexit 0\n",
                log = log.display()
            ),
        )
        .unwrap();
        let resolver = ExternalRepoResolver {
            workspace: workspace.path().to_path_buf(),
            bazel: PathBuf::from("/bin/sh"),
            output_base,
            startup_options: vec![script.to_str().unwrap().to_owned()],
            ..Default::default()
        };
        assert_eq!(
            resolver.resolve("dep").unwrap(),
            external.join("+_repo_rules+dep")
        );
        let invocations = fs::read_to_string(&log).unwrap();
        assert_eq!(
            invocations.lines().collect::<Vec<_>>(),
            [
                "mod dump_repo_mapping ",
                "query @dep//... --keep_going --output location",
            ]
        );
    }

    /// Invoke the installed shell instead of executing a just-written file while other
    /// tests are spawning processes. The stub records only arguments sent by the resolver.
    #[cfg(unix)]
    fn stub_resolver(
        workspace: &Path,
        output_base: PathBuf,
        log: &Path,
        stdout: &str,
    ) -> ExternalRepoResolver {
        ExternalRepoResolver {
            workspace: workspace.to_owned(),
            output_base,
            bazel: "/bin/sh".into(),
            startup_options: vec![
                "-c".to_owned(),
                r#"log=$1
stdout=$2
shift 2
printf '%s\n' "$*" >> "$log"
printf '%s\n' "$stdout"
"#
                .to_owned(),
                "stub-bazel".to_owned(),
                log.to_str().unwrap().to_owned(),
                stdout.to_owned(),
            ],
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn external_repo_resolver_uses_repo_mapping_and_resolves_once() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        let external = output_base.join("external");
        // Only the canonical directory exists, as under Bzlmod.
        let canonical = external.join("rules_req_compile++requirements+pip_deps");
        fs::create_dir_all(&canonical).unwrap();
        let log = workspace.path().join("bazel.log");
        let resolver = stub_resolver(
            workspace.path(),
            output_base,
            &log,
            r#"{"pip_deps": "rules_req_compile++requirements+pip_deps"}"#,
        );

        for _ in 0..5 {
            assert_eq!(resolver.resolve("pip_deps").unwrap(), canonical);
        }

        // One `mod dump_repo_mapping`, and no `query` fallback, for five lookups.
        let invocations = fs::read_to_string(&log).unwrap();
        assert_eq!(
            invocations.lines().collect::<Vec<_>>(),
            ["mod dump_repo_mapping "]
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_repo_resolver_falls_back_to_query_and_caches_misses() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        let external = output_base.join("external");
        fs::create_dir_all(external.join("queried+1.0")).unwrap();
        let log = workspace.path().join("bazel.log");
        // The mapping has no entry for `queried`, so resolution falls through to
        // `bazel query`; the stub answers both with the same location line.
        let mut resolver = stub_resolver(
            workspace.path(),
            output_base,
            &log,
            &format!(
                "{}/queried+1.0/pkg/BUILD:1:1: source file @queried//pkg:BUILD",
                external.display()
            ),
        );
        resolver
            .startup_options
            .push("--max_idle_secs=17".to_owned());

        for _ in 0..3 {
            assert_eq!(
                resolver.resolve("queried").unwrap(),
                external.join("queried+1.0")
            );
        }

        let invocations = fs::read_to_string(&log).unwrap();
        assert_eq!(
            invocations.lines().collect::<Vec<_>>(),
            [
                "--max_idle_secs=17 mod dump_repo_mapping ",
                "--max_idle_secs=17 query @queried//... --keep_going --output location",
            ]
        );
    }

    #[test]
    fn parse_apparent_repo_mapping_skips_unusable_entries() {
        let mapping = parse_apparent_repo_mapping(
            "not json\n{\"apparent\": \"canonical+1.0\", \"\": \"skipped\", \"empty\": \"\", \"wrong_type\": 7}\n[\"not an object\"]\n",
        );
        assert_eq!(
            mapping,
            HashMap::from([("apparent".to_owned(), "canonical+1.0".to_owned())])
        );
    }

    #[cfg(unix)]
    #[test]
    fn source_hash_tracks_owner_executable_but_ignores_group_and_other_bits() {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("path/to/script.sh");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "#!/bin/sh\necho hi\n").unwrap();
        let resolver = ExternalRepoResolver {
            workspace: workspace.path().to_path_buf(),
            bazel: PathBuf::from("bazel"),
            output_base: workspace.path().join("output"),
            ..Default::default()
        };
        let modified = BTreeSet::new();
        let hasher = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: resolver,
        };
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&file, permissions.clone()).unwrap();
        let baseline = hasher.digest("//path/to:script.sh", b"seed").unwrap();

        permissions.set_mode(0o655);
        fs::set_permissions(&file, permissions.clone()).unwrap();
        assert_eq!(
            hasher.digest("//path/to:script.sh", b"seed").unwrap(),
            baseline
        );

        permissions.set_mode(0o744);
        fs::set_permissions(&file, permissions).unwrap();
        assert_ne!(
            hasher.digest("//path/to:script.sh", b"seed").unwrap(),
            baseline
        );
    }

    #[test]
    fn source_hash_distinguishes_empty_missing_and_unrecognized_labels() {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("path/to/empty.txt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "").unwrap();
        let resolver = ExternalRepoResolver {
            workspace: workspace.path().to_path_buf(),
            bazel: PathBuf::from("bazel"),
            output_base: workspace.path().join("output"),
            ..Default::default()
        };
        let modified = BTreeSet::new();
        let hasher = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: resolver,
        };
        let canonical = fs::canonicalize(workspace.path()).unwrap();
        let observe = |label: &str, relative: &str| {
            let location = format!("{}:1:1", canonical.join(relative).display());
            hasher
                .digest_source_with_observation(label, b"seed", true, Some((&canonical, &location)))
                .unwrap()
        };
        let existing = hasher.digest("//path/to:empty.txt", b"seed").unwrap();
        assert_eq!(
            observe("//path/to:empty.txt", "path/to/empty.txt"),
            (existing, true)
        );
        fs::remove_file(&file).unwrap();
        let missing = hasher.digest("//path/to:empty.txt", b"seed").unwrap();
        assert_ne!(existing, missing);
        assert_eq!(
            observe("//path/to:empty.txt", "path/to/empty.txt"),
            (missing, false)
        );
        assert_eq!(
            hasher.digest("@not_a_valid_label", b"seed").unwrap(),
            <DigestBytes>::from(Sha256::digest([]))
        );
        assert_eq!(
            hasher.digest("not-a-bazel-label", b"seed").unwrap(),
            <DigestBytes>::from(Sha256::digest([]))
        );
        assert!(!observe("not-a-bazel-label", "path/to/empty.txt").1);
        assert!(hasher
            .soft_digest("//path/to:empty.txt", b"seed")
            .unwrap()
            .is_none());
        assert!(hasher
            .soft_digest("@repo//:file", b"seed")
            .unwrap()
            .is_none());
        fs::create_dir(workspace.path().join("path/to/directory")).unwrap();
        assert!(!observe("//path/to:directory", "path/to/directory").1);
        #[cfg(unix)]
        {
            let referent = workspace.path().join("path/to/real.txt");
            fs::write(&referent, "").unwrap();
            std::os::unix::fs::symlink(&referent, &file).unwrap();
            assert_eq!(
                observe("//path/to:empty.txt", "path/to/empty.txt"),
                (existing, false)
            );
            std::os::unix::fs::symlink(
                workspace.path().join("path/to"),
                workspace.path().join("path/linked"),
            )
            .unwrap();
            assert!(!observe("//path/linked:real.txt", "path/linked/real.txt").1);
        }
    }

    #[test]
    #[cfg(unix)]
    fn verified_external_regular_file_is_the_file_read_by_the_normal_hash() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(workspace.path()).unwrap();
        let output_base = canonical.join("output");
        let mount = output_base.join("external/module++extension+repo");
        let tree = canonical.join("contents/selected");
        fs::create_dir_all(tree.join("pkg")).unwrap();
        fs::create_dir_all(mount.parent().unwrap()).unwrap();
        symlink(&tree, &mount).unwrap();
        let file = mount.join("pkg/input");
        fs::write(&file, "first").unwrap();
        let modified = BTreeSet::new();
        let resolver = ExternalRepoResolver {
            output_base,
            repo_mapping: Arc::new(OnceLock::from(HashMap::from([(
                "alias".to_owned(),
                "module++extension+repo".to_owned(),
            )]))),
            ..Default::default()
        };
        let hasher = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: &canonical,
            content_hashes: None,
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: resolver,
        };
        let observe = |label, selected: &Path| {
            let location = format!("{}:1:1", selected.display());
            hasher
                .digest_source_with_observation(label, b"seed", true, Some((&canonical, &location)))
                .unwrap()
        };
        let label = "@@module++extension+repo//pkg:input";
        let original = hasher.digest_source(label, b"seed", true).unwrap();
        assert_eq!(observe(label, &file), (original, true));
        assert_eq!(observe(label, &tree.join("pkg/input")), (original, true));
        assert_eq!(observe(label, &tree.join("other")), (original, false));
        assert!(!observe("@absent//pkg:input", &file).1);
        // The normal hasher did not read an unenrolled apparent spelling under this projection.
        assert!(!observe("@alias//pkg:input", &file).1);
        fs::write(&file, "second").unwrap();
        let (changed, observed) = observe(label, &file);
        assert!(observed);
        assert_ne!(changed, original);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        let (executable, observed) = observe(label, &file);
        assert!(observed);
        assert_ne!(executable, changed);
        let opened = File::open(&file).unwrap();
        let before = opened.metadata().unwrap();
        fs::rename(&file, tree.join("saved")).unwrap();
        fs::write(&file, "second").unwrap();
        assert!(!hasher.observed_external_file(
            label,
            file.to_str().unwrap(),
            &file,
            &opened,
            Some(&before)
        ));
        symlink("pkg", mount.join("indirect")).unwrap();
        assert!(
            !observe(
                "@@module++extension+repo//indirect:input",
                &mount.join("indirect/input")
            )
            .1
        );
        fs::remove_file(&file).unwrap();
        symlink("../saved", &file).unwrap();
        assert!(!observe(label, &file).1);
        fs::remove_file(&file).unwrap();
        assert!(!observe(label, &file).1);
        fs::create_dir(&file).unwrap();
        assert!(!observe(label, &file).1);
    }

    #[test]
    fn source_hash_accepts_main_repo_label_forms_and_content_hash_keys() {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("path/to/file.txt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "on disk").unwrap();
        let content_hashes = BTreeMap::from([
            ("path/to/file.txt".to_owned(), "provided".to_owned()),
            (
                "external/ext/path/to/file.txt".to_owned(),
                "external-provided".to_owned(),
            ),
        ]);
        let external_file = workspace
            .path()
            .join("output/external/ext/path/to/file.txt");
        fs::create_dir_all(external_file.parent().unwrap()).unwrap();
        fs::write(&external_file, "external disk").unwrap();
        let resolver = ExternalRepoResolver {
            workspace: workspace.path().to_path_buf(),
            bazel: PathBuf::from("bazel"),
            output_base: workspace.path().join("output"),
            // A WORKSPACE-style repository: no mapping, so `external/ext` is found by name
            // without reaching for a Bazel binary.
            repo_mapping: Arc::new(OnceLock::from(HashMap::new())),
            ..Default::default()
        };
        let modified = BTreeSet::new();
        let hasher = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: Some(&content_hashes),
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::from(["ext".to_owned()]),
            external_resolver: resolver,
        };
        let plain = hasher.digest("//path/to:file.txt", b"seed").unwrap();
        assert_ne!(
            hasher.digest("@//path/to:file.txt", b"seed").unwrap(),
            plain
        );
        assert_ne!(
            hasher.digest("@@//path/to:file.txt", b"seed").unwrap(),
            plain
        );
        assert_ne!(
            hasher.digest("//:path/to/file.txt", b"seed").unwrap(),
            <DigestBytes>::from(Sha256::digest([]))
        );
        assert_ne!(
            hasher.digest("@ext//path/to:file.txt", b"seed").unwrap(),
            <DigestBytes>::from(Sha256::digest([]))
        );

        let not_fine_grained = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: Some(&content_hashes),
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: hasher.external_resolver.clone(),
        };
        assert_eq!(
            not_fine_grained
                .digest("@ext//path/to:file.txt", b"seed")
                .unwrap(),
            <DigestBytes>::from(Sha256::digest([]))
        );
    }

    #[test]
    fn unread_external_sources_leave_no_entry() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        for file in [
            "ext/read.txt",
            "unread+/a.txt",
            "unread+/b.txt",
            "sole+/first.txt",
            "sole+/second.txt",
        ] {
            let path = output_base.join("external").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        fs::create_dir_all(workspace.path().join("pkg")).unwrap();
        fs::write(workspace.path().join("pkg/main.txt"), "main").unwrap();
        let mut options = hash_options(workspace.path());
        options.bazel.fine_grained_external_repos = BTreeSet::from(["ext".to_owned()]);
        let sources = [
            "//pkg:main.txt",
            "@ext//:read.txt",
            "@@unread+//:a.txt",
            "@@unread+//:b.txt",
            "@@sole+//:first.txt",
            "@@sole+//:second.txt",
        ];
        let targets = || {
            let mut targets = vec![
                rule_target(Rule {
                    name: "//pkg:consumer".into(),
                    rule_class: "filegroup".into(),
                    rule_input: sources.iter().map(|&label| label.into()).collect(),
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "@@unread+//:lib".into(),
                    rule_class: "filegroup".into(),
                    rule_input: vec!["@@unread+//:a.txt".into()],
                    ..Default::default()
                }),
            ];
            targets.extend(sources.iter().map(|label| source_target(label, &[])));
            targets
        };
        let hash = |options: &HashOptions| {
            hash_targets_with_environment(
                options,
                targets(),
                PreparedRules::default(),
                ExternalRepoResolver {
                    workspace: options.bazel.workspace.clone(),
                    bazel: options.bazel.bazel.clone(),
                    output_base: output_base.clone(),
                    repo_mapping: Arc::new(OnceLock::from(HashMap::new())),
                    ..Default::default()
                },
                Some(r#"{"name":"root"}"#.to_owned()),
                None,
                None,
            )
            .unwrap()
        };
        let all_sources = |hashed: &HashFileData| {
            sources
                .iter()
                .all(|label| hashed.hashes.contains_key(*label))
        };

        // Full source hashing reads every returned external source, so each keeps its entry.
        assert!(all_sources(&hash(&options)));

        // With a content map, as `serve` seeds from `git ls-tree`, sources outside the main
        // repository and the fine-grained ones are not read. Their entries are dropped, except the
        // first of a repository with no other entry, which keeps it visible to module changes.
        let content_hashes = BTreeMap::from([("pkg/main.txt".to_owned(), "main".to_owned())]);
        options.content_hashes = Some(content_hashes);
        let hashed = hash(&options);
        assert_eq!(
            hashed.hashes.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "//pkg:consumer",
                "//pkg:main.txt",
                "@@sole+//:first.txt",
                "@@unread+//:lib",
                "@ext//:read.txt",
            ]
        );
        // Source digests fold into their consumers, so no dependency edge names a dropped entry.
        assert!(hashed
            .dep_edges
            .values()
            .flatten()
            .all(|label| hashed.hashes.contains_key(label)));

        // cquery output keeps every source.
        options.bazel.use_cquery = true;
        assert!(all_sources(&hash(&options)));
    }

    #[test]
    fn source_hash_covers_directory_contents() {
        let workspace = tempfile::tempdir().unwrap();
        let directory = workspace.path().join("pkg/testdata");
        fs::create_dir_all(directory.join("nested")).unwrap();
        fs::write(directory.join("a.txt"), "a").unwrap();
        fs::write(directory.join("nested/b.txt"), "b").unwrap();
        let resolver = ExternalRepoResolver {
            workspace: workspace.path().to_path_buf(),
            bazel: PathBuf::from("bazel"),
            output_base: workspace.path().join("output"),
            ..Default::default()
        };
        let modified = BTreeSet::new();
        let hasher = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: resolver.clone(),
        };
        let baseline = hasher.digest("//pkg:testdata", b"seed").unwrap();
        assert_eq!(baseline, hasher.digest("//pkg:testdata", b"seed").unwrap());

        // An edit deep inside the tree moves the digest; so does the shape of the tree.
        fs::write(directory.join("nested/b.txt"), "changed").unwrap();
        let edited = hasher.digest("//pkg:testdata", b"seed").unwrap();
        assert_ne!(edited, baseline);
        fs::rename(directory.join("a.txt"), directory.join("c.txt")).unwrap();
        let renamed = hasher.digest("//pkg:testdata", b"seed").unwrap();
        assert_ne!(renamed, edited);
        fs::create_dir(directory.join("empty")).unwrap();
        let with_empty_dir = hasher.digest("//pkg:testdata", b"seed").unwrap();
        assert_ne!(with_empty_dir, renamed);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("c.txt", directory.join("link")).unwrap();
            let with_link = hasher.digest("//pkg:testdata", b"seed").unwrap();
            assert_ne!(with_link, with_empty_dir);
            fs::remove_file(directory.join("link")).unwrap();
            std::os::unix::fs::symlink("nested/b.txt", directory.join("link")).unwrap();
            assert_ne!(hasher.digest("//pkg:testdata", b"seed").unwrap(), with_link);
            fs::remove_file(directory.join("link")).unwrap();
        }

        // A directory is never confused with a missing path or an empty file.
        fs::remove_dir_all(&directory).unwrap();
        let missing = hasher.digest("//pkg:testdata", b"seed").unwrap();
        fs::write(&directory, "").unwrap();
        let empty_file = hasher.digest("//pkg:testdata", b"seed").unwrap();
        fs::remove_file(&directory).unwrap();
        fs::create_dir_all(&directory).unwrap();
        let empty_dir = hasher.digest("//pkg:testdata", b"seed").unwrap();
        assert_ne!(missing, empty_dir);
        assert_ne!(empty_file, empty_dir);

        // With a modified-paths scope, the tree is read only when a listed path is inside it.
        fs::write(directory.join("a.txt"), "a").unwrap();
        let unrelated = BTreeSet::from([PathBuf::from("other/file.txt")]);
        let scoped_out = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &unrelated,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: resolver.clone(),
        };
        let skipped = scoped_out.digest("//pkg:testdata", b"seed").unwrap();
        fs::write(directory.join("a.txt"), "edited").unwrap();
        assert_eq!(
            scoped_out.digest("//pkg:testdata", b"seed").unwrap(),
            skipped
        );
        let inside = BTreeSet::from([PathBuf::from("pkg/testdata/a.txt")]);
        let scoped_in = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &inside,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: resolver,
        };
        assert_ne!(
            scoped_in.digest("//pkg:testdata", b"seed").unwrap(),
            skipped
        );
        assert_eq!(
            scoped_in.digest("//pkg:testdata", b"seed").unwrap(),
            hasher.digest("//pkg:testdata", b"seed").unwrap()
        );
    }

    #[test]
    fn external_rule_digest_ignores_urls_when_content_is_pinned() {
        fn string(name: &str, value: &str) -> Attribute {
            Attribute {
                name: name.into(),
                r#type: attribute::Discriminator::String,
                string_value: Some(value.into()),
                ..Default::default()
            }
        }
        fn urls(values: &[&str]) -> Attribute {
            Attribute {
                name: "urls".into(),
                r#type: attribute::Discriminator::StringList,
                string_list_value: values.iter().map(|value| (*value).into()).collect(),
                ..Default::default()
            }
        }
        let pinned = Rule {
            name: "//external:dep".into(),
            rule_class: "http_archive".into(),
            attribute: vec![
                urls(&["https://mirror-a/dep.tar.gz"]),
                string("url", "https://mirror-a/dep.tar.gz"),
                string("sha256", "abc"),
            ],
            ..Default::default()
        };
        let mut moved = pinned.clone();
        moved.attribute[0] = urls(&["https://mirror-b/dep.tar.gz"]);
        moved.attribute[1] = string("url", "https://mirror-b/dep.tar.gz");
        let none = HashSet::new();
        assert_eq!(
            rule_definition_digest(&pinned, &none),
            rule_definition_digest(&moved, &none)
        );

        let mut new_content = moved.clone();
        new_content.attribute[2] = string("sha256", "def");
        assert_ne!(
            rule_definition_digest(&moved, &none),
            rule_definition_digest(&new_content, &none)
        );

        // `integrity` pins content the same way; an empty pin does not.
        let mut integrity = pinned.clone();
        integrity.attribute[2] = string("integrity", "sha256-abc");
        let mut integrity_moved = moved.clone();
        integrity_moved.attribute[2] = string("integrity", "sha256-abc");
        assert_eq!(
            rule_definition_digest(&integrity, &none),
            rule_definition_digest(&integrity_moved, &none)
        );
        let mut unpinned = pinned.clone();
        unpinned.attribute[2] = string("sha256", "");
        let mut unpinned_moved = moved.clone();
        unpinned_moved.attribute[2] = string("sha256", "");
        assert_ne!(
            rule_definition_digest(&unpinned, &none),
            rule_definition_digest(&unpinned_moved, &none)
        );

        // Only repository rules are normalized; a main-repo rule keeps its URL attributes.
        let mut main_repo = pinned.clone();
        main_repo.name = "//tools:fetch".into();
        let mut main_repo_moved = moved.clone();
        main_repo_moved.name = "//tools:fetch".into();
        assert_ne!(
            rule_definition_digest(&main_repo, &none),
            rule_definition_digest(&main_repo_moved, &none)
        );
    }

    #[test]
    fn external_rule_digest_ignores_registry_urls_pinned_by_their_integrity() {
        use crate::proto::blaze_query::{StringDictEntry, StringListDictEntry};

        fn dict(name: &str, entries: Vec<(String, String)>) -> Attribute {
            Attribute {
                name: name.into(),
                r#type: attribute::Discriminator::StringDict,
                string_dict_value: entries
                    .into_iter()
                    .map(|(key, value)| StringDictEntry {
                        key,
                        value,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }
        }
        // A registry inside the workspace, as Bazel expands `file://%workspace%/registry`.
        fn registry_rule(
            root: &str,
            patches: &[(&str, &str)],
            overlay_integrity: &str,
            module_integrity: &str,
        ) -> Rule {
            Rule {
                name: "//external:dep".into(),
                rule_class: "http_archive".into(),
                attribute: vec![
                    dict(
                        "remote_file_integrity",
                        vec![("BUILD.bazel".into(), overlay_integrity.into())],
                    ),
                    Attribute {
                        name: "remote_file_urls".into(),
                        r#type: attribute::Discriminator::StringListDict,
                        string_list_dict_value: vec![StringListDictEntry {
                            key: "BUILD.bazel".into(),
                            value: vec![format!("file://{root}/registry/overlay/BUILD.bazel")],
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    Attribute {
                        name: "remote_module_file_integrity".into(),
                        r#type: attribute::Discriminator::String,
                        string_value: Some(module_integrity.into()),
                        ..Default::default()
                    },
                    Attribute {
                        name: "remote_module_file_urls".into(),
                        r#type: attribute::Discriminator::StringList,
                        string_list_value: vec![format!("file://{root}/registry/MODULE.bazel")],
                        ..Default::default()
                    },
                    dict(
                        "remote_patches",
                        patches
                            .iter()
                            .map(|(name, integrity)| {
                                (
                                    format!("file://{root}/registry/patches/{name}"),
                                    (*integrity).into(),
                                )
                            })
                            .collect(),
                    ),
                ],
                ..Default::default()
            }
        }
        let none = HashSet::new();
        let patches = [("a.patch", "sha256-a"), ("b.patch", "sha256-b")];
        let at = |root: &str, patches: &[(&str, &str)], overlay: &str, module: &str| {
            rule_definition_digest(&registry_rule(root, patches, overlay, module), &none)
        };
        let here = at(
            "/checkouts/one",
            &patches,
            "sha256-overlay",
            "sha256-module",
        );
        assert_eq!(
            here,
            at(
                "/checkouts/two",
                &patches,
                "sha256-overlay",
                "sha256-module"
            )
        );

        // The pins still count: a changed or reordered patch, or a changed overlay file or
        // MODULE.bazel, is a different repository.
        let changed_patch = [("a.patch", "sha256-a2"), ("b.patch", "sha256-b")];
        let reordered = [("b.patch", "sha256-b"), ("a.patch", "sha256-a")];
        for changed in [
            at(
                "/checkouts/one",
                &changed_patch,
                "sha256-overlay",
                "sha256-module",
            ),
            at(
                "/checkouts/one",
                &reordered,
                "sha256-overlay",
                "sha256-module",
            ),
            at(
                "/checkouts/one",
                &patches,
                "sha256-overlay2",
                "sha256-module",
            ),
            at(
                "/checkouts/one",
                &patches,
                "sha256-overlay",
                "sha256-module2",
            ),
        ] {
            assert_ne!(here, changed);
        }

        // A URL that its integrity does not pin still counts, for each kind on its own.
        let unpinned_patch = [("a.patch", ""), ("b.patch", "sha256-b")];
        for (patches, overlay, module) in [
            (&unpinned_patch[..], "sha256-overlay", "sha256-module"),
            (&patches[..], "", "sha256-module"),
            (&patches[..], "sha256-overlay", ""),
        ] {
            assert_ne!(
                at("/checkouts/one", patches, overlay, module),
                at("/checkouts/two", patches, overlay, module)
            );
        }
    }

    #[test]
    fn soft_digest_rejects_directories() {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(workspace.path().join("path/to/dir")).unwrap();
        let resolver = ExternalRepoResolver {
            workspace: workspace.path().to_path_buf(),
            bazel: PathBuf::from("bazel"),
            output_base: workspace.path().join("output"),
            ..Default::default()
        };
        let modified = BTreeSet::new();
        let hasher = SourceHasher {
            fine_grained_index: OnceLock::new(),
            tree: None,
            workspace: workspace.path(),
            content_hashes: None,
            modified_filepaths: &modified,
            fine_grained_external_repos: BTreeSet::new(),
            external_resolver: resolver,
        };
        assert!(hasher
            .soft_digest("//path/to:dir", b"seed")
            .unwrap()
            .is_none());
    }
    fn configured_input(label: &str, checksum: Option<&str>) -> ConfiguredRuleInput {
        ConfiguredRuleInput {
            label: Some(label.to_owned()),
            configuration_checksum: checksum.map(str::to_owned),
            ..Default::default()
        }
    }

    /// Tinder/bazel-diff#512: `//:app` is analyzed twice. In the default configuration it
    /// depends on `//:helper`; `//:helper` transitions it into a bootstrap configuration where
    /// it has no deps. Collapsing the two by label made the edge from `//:helper` point back at
    /// the instance that depends on `//:helper`, which is a cycle only on paper.
    #[test]
    fn configured_instances_of_a_label_are_distinct_nodes() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        fs::write(workspace.path().join("input.txt"), "before").unwrap();
        let mut options = hash_options(workspace.path());
        options.bazel.use_cquery = true;
        let targets = || {
            vec![
                source_target("//:input.txt", &[]),
                rule_target(Rule {
                    name: "//:app|aa".into(),
                    rule_class: "node".into(),
                    configured_rule_input: vec![configured_input("//:helper", Some("aa"))],
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//:app|bb".into(),
                    rule_class: "node".into(),
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//:helper|aa".into(),
                    rule_class: "helper".into(),
                    configured_rule_input: vec![
                        configured_input("//:app", Some("bb")),
                        configured_input("//:input.txt", None),
                    ],
                    ..Default::default()
                }),
            ]
        };
        let before = hash_targets_for_test(&options, targets(), &output_base).unwrap();
        assert_eq!(
            before.hashes.keys().collect::<Vec<_>>(),
            ["//:app", "//:helper", "//:input.txt"]
        );
        assert_eq!(before.dep_edges["//:app"], ["//:helper"]);
        assert_eq!(before.dep_edges["//:helper"], ["//:app"]);

        fs::write(workspace.path().join("input.txt"), "after").unwrap();
        let after = hash_targets_for_test(&options, targets(), &output_base).unwrap();
        assert_ne!(
            before.hashes["//:helper"].hash,
            after.hashes["//:helper"].hash
        );
        assert_ne!(
            before.hashes["//:app"].hash, after.hashes["//:app"].hash,
            "the change reaches //:app through its default-configuration instance"
        );
    }

    #[test]
    fn a_bare_label_can_collide_with_a_checksum_suffix_in_full_key_order() {
        let rows = [
            ("//:a", "//:first"),
            ("//:a0", "//:middle"),
            ("//:a|ab", "//:last"),
        ]
        .map(|(key, dependency)| {
            (
                key.to_owned(),
                "Rule",
                TargetDigest {
                    overall: [0; 32],
                    direct: [0; 32],
                    deps: Some(Rc::new(vec![dependency.to_owned()])),
                },
            )
        });
        let (hashes, edges) = aggregate_by_label(rows.into(), true);
        assert_eq!(hashes.len(), 2);
        assert_ne!(hashes["//:a"].hash, hashes["//:a0"].hash);
        assert_eq!(edges["//:a"], ["//:first", "//:last"]);
    }

    #[test]
    fn single_configured_instance_hashes_like_a_bare_label() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let mut options = hash_options(workspace.path());
        options.bazel.use_cquery = true;
        let rule = |name: &str| {
            rule_target(Rule {
                name: name.into(),
                rule_class: "node".into(),
                attribute: vec![string_list_attribute("tags", &["t"])],
                ..Default::default()
            })
        };
        let configured =
            hash_targets_for_test(&options, vec![rule("//:a|aa")], &output_base).unwrap();
        let bare = hash_targets_for_test(&options, vec![rule("//:a")], &output_base).unwrap();
        assert_eq!(configured.hashes["//:a"], bare.hashes["//:a"]);
    }

    #[test]
    fn configured_input_outside_the_result_falls_back_to_the_label() {
        let workspace = tempfile::tempdir().unwrap();
        let output_base = workspace.path().join("output");
        fs::create_dir_all(output_base.join("external")).unwrap();
        let mut options = hash_options(workspace.path());
        options.bazel.use_cquery = true;
        // //:lib's edge names an instance of //:tool that is not in the result; it resolves to
        // the instance that is. //:tool's edge back to an absent instance of //:lib would only
        // resolve to the //:lib being hashed, so it is dropped rather than reported as a cycle.
        let data = hash_targets_for_test(
            &options,
            vec![
                rule_target(Rule {
                    name: "//:lib|aa".into(),
                    rule_class: "node".into(),
                    configured_rule_input: vec![configured_input("//:tool", Some("cc"))],
                    ..Default::default()
                }),
                rule_target(Rule {
                    name: "//:tool|bb".into(),
                    rule_class: "node".into(),
                    configured_rule_input: vec![configured_input("//:lib", Some("zz"))],
                    ..Default::default()
                }),
            ],
            &output_base,
        )
        .unwrap();
        assert_eq!(data.dep_edges["//:lib"], ["//:tool"]);
        assert!(data.dep_edges["//:tool"].is_empty());
    }
}
