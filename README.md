# bazel-diff

[![Build status](https://github.com/Tinder/bazel-diff/actions/workflows/ci.yaml/badge.svg?branch=master)](https://github.com/Tinder/bazel-diff/actions/workflows/ci.yaml)
[![Coverage](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/Tinder/bazel-diff/master/coverage.json)](https://github.com/Tinder/bazel-diff/actions/workflows/ci.yaml)

`bazel-diff` is a command line tool for Bazel projects that allows users to determine the exact affected set of impacted targets between two Git revisions. Using this set, users can test or build the exact modified set of targets.

`bazel-diff` offers several key advantages over rolling your own target diffing solution

1. `bazel-diff` is designed for very large Bazel projects. We stream Bazel Query's `streamed_proto` output message by message instead of loading it whole, which allows you to parse Gigabyte or larger protobuf outputs. We have tested it with projects containing hundreds of thousands of targets.
2. We avoid usage of large command line query lists when interacting with Bazel, [issue here](https://github.com/bazelbuild/bazel/issues/8609). When you interact with Bazel with thousands of query parameters you can reach an upper maximum limit, seeing this error `bash: /usr/local/bin/bazel: Argument list too long`. `bazel-diff` is smart enough to avoid these errors.
3. `bazel-diff` has been tested with file renames, deletions, and modifications. Works on `bzl` files, `WORKSPACE` files, `BUILD` files and regular files

Track the feature request for target diffing in Bazel [here](https://github.com/bazelbuild/bazel/issues/7962)

This approach was inspired by the [following BazelConf talk](https://www.youtube.com/watch?v=9Dk7mtIm7_A) by Benjamin Peterson.

> There are simpler and faster ways to approximate the affected set of targets.
> However an incorrect solution can result in a system you can't trust,
> because tests could be broken at a commit where you didn't select to run them.
> Then you can't rely on green-to-red (or red-to-green) transitions and
> lose much of the value from your CI system as breakages can be discovered
> later on unrelated commits.

## Prerequisites

* Git
* Bazel 8 or higher (use the latest release for your major version)

Bazel needs a JDK; the `bazel-diff` binary does not.

## Getting Started

To start using `bazel-diff` immediately, simply clone down the repo and then run the example shell script:

```terminal
git clone https://github.com/Tinder/bazel-diff.git
cd bazel-diff
./bazel-diff-example.sh WORKSPACE_PATH BAZEL_PATH START_GIT_REVISION END_GIT_REVISION
```

Here is a breakdown of those arguments:

* `WORKSPACE_PATH`: Path to directory containing your `WORKSPACE` file in your Bazel project.
* `BAZEL_PATH`: Path to your Bazel executable
* `START_GIT_REVISION`: Starting Git Branch or SHA for your desired commit range
* `END_GIT_REVISION`: Final Git Branch or SHA for your desired commit range

You can see the example shell script in action below:

![Demo](demo.gif)

Open `bazel-diff-example.sh` to see how this is implemented. This is purely an example use-case, but it is a great starting point to using `bazel-diff`.

## With Aspect CLI

Aspect's Extension Language (AXL) allows the shell script above to be expressed in Starlark, and exposed as an `impacted` command on your terminal.

See https://github.com/aspect-extensions/impacted

## How it works

`bazel-diff` works as follows

* The previous revision is checked out, then we run `generate-hashes`. This gives us the hashmap representation for the entire Bazel graph, then we write this JSON to a file.

* Next we checkout the initial revision, then we run `generate-hashes` and write that JSON to a file. Now we have our final hashmap representation for the Bazel graph.

* We run `bazel-diff` on the starting and final JSON hash filepaths to get our impacted set of targets. This impacted set of targets is written to a file.

## Possible toolchain readers

For ordinary queries, pass `--includeToolchainInputs` to a fresh `generate-hashes` at both revisions and request `--depEdgesFile` at the final revision. The hash file records the native toolchain declarations the query returned. Shallow metadata reads recover their implementation and type attributes and follow literal type aliases already in the query result. Partial derivation cannot establish these supplemental observations and omits the index. The head file also preserves references to those types before external inputs are mapped to repository nodes.

Pass the head edge file and `--toolchainCandidatesFile=possible.json` to `get-impacted-targets`. Its usual impact output retains its existing format. The additional file lists `possibleTypes`, `possibleReaders`, and unresolved observations. A type belongs in the result when its observed declaration bindings or the associated hashes differ or cannot be compared. A change to the recorded module graph also makes the observed types possible. A reader can reference a type as ordinary data, and its configured build may stay unchanged.

These observations supplement an existing selection. The file reports `complete: false` even when `unresolved` is empty. Bazel versions differ in which implicit type dependencies they emit, and a registration priority change can switch the selected compiler while every observed target hash stays equal. Absence from this file cannot exclude a job.

## Configured Root Hashing

`--useCquery` normally combines every configured instance of a label into one
hash. This can select a stable requested target when another root
uses the same label with a different compiler or `select()` result.

Use `--cqueryRootExpression` to report the instances Bazel selects for the
requested roots:

```bash
bazel-diff generate-hashes -w /path/to/workspace -b bazel --useCquery \
  --cqueryRootExpression='set(//app:test //lib:test)' \
  --depEdgesFile deps.json final_hashes.json
```

Bazel resolves `config((expression), target)` separately at each revision;
`bazel-diff` hashes their dependencies together. Root sets and fine repository
lists may differ as targets and repositories appear or disappear. Keep different
build or test profiles in separate comparisons, using their corresponding
`--cqueryCommandOptions`. If Bazel returns distinct targets with the same label
and configuration checksum, generation fails. This can happen when toolchain
resolution forces the same implementation onto different execution platforms.

For a large expression, use `--cqueryRootExpressionFile roots.query`. Its UTF-8
contents feed the same query and cache identity as the inline form. The file
form keeps the expression out of the process argument list; a literal
`--universe_scope` still uses that list, so omit it only when Bazel's inferred
universe describes the intended profile. Both root options require
`--useCquery` and conflict with `--cqueryExpression` and each other.

The hash JSON contains only resolved bare root labels in `hashes`.
`metadata.configuredRoots` version 2 stores the mapping from roots to instances
and configured hashes; the usual flat edge file retains configured dependencies.
Native impact results remain bare root labels, while distance and `explain`
walks retain configured causes. Direct JSON consumers need the configured
metadata and edge file to calculate distances. The edge file keeps its existing
trusted companion contract. Native commands reject comparisons between legacy
and configured root hashes.

A verified empty selection produces an empty root artifact. Unresolved root
identities and ambiguous bare keys fail generation. `bazel-diff` controls the
cquery serialization needed for this model; other query filters still apply.
Partial graph mode remains incompatible with cquery.

### Verified Configured Roots

Add `--verifyConfiguredRoots` to both rooted generations when a caller needs to
distinguish a verified stable configured input graph from an unknown result:

```bash
bazel-diff generate-hashes -w /path/to/base -b bazel --useCquery \
  --cqueryRootExpressionFile roots.query --verifyConfiguredRoots \
  --includeTargetType base_hashes.json
bazel-diff generate-hashes -w /path/to/head -b bazel --useCquery \
  --cqueryRootExpressionFile roots.query --verifyConfiguredRoots \
  --includeTargetType --depEdgesFile deps.json final_hashes.json
```

This opt-in mode keeps the normal configured hashes and dependency edges. It
also runs a fresh cquery with the same workspace, startup options and cquery
options. The verification view enables `implicit_deps`, `tool_deps`,
`nodep_deps`, and `include_aspects` so a filtered dependency cannot be mistaken
for an absent one. It requests the full attributes and typed explicit aspect
serialization needed to check coverage. These extra edges establish coverage;
they do not become positive impact paths.

Verification requires a Bazel producer with typed explicit aspect output, such
as [Bazel #32496](https://github.com/bazelbuild/bazel/pull/32496). Its completion
marker can establish that the requested view contains no aspects; streamed output
must end with the separate marker frame. Older output still requires an actual
typed aspect record, which may be independent of a supported root. Verification
also requires a successful query: partial or failed output leaves the normal
hashes available without negative authority, even when it contains a marker.

The initial supported roots are in the main repository and reach no aspect
application. Each prerequisite in the full view must match the exact input used by
the normal hash. A source qualifies only when that hash read a real regular file
in the main workspace at the location Bazel returned. Missing files, directories,
internal symlinks and external source views remain unknown. Package features and
SourceFile rows for BUILD files with loads also remain unknown. The verifier
separately binds the rule class and BUILD filename. A BUILD rename cannot be
certified stable when the normal hash stays equal.

`metadata.configuredRoots.verifiedRoots` maps covered endpoint roots to opaque
context digests. The comparator uses these with the normal hashes, full configured
root identities, and successful usable module snapshots. Historical files have no
such authority. This mode requires fresh physical hashes and rejects partial/base
reuse, overrides for content or modified files, ignored attributes, and target
exclusions. It is available only on `generate-hashes`.

Use the same worker for both captures and each revision's actual workspace and
build configuration, including consistent repository options for
supplementary commands. This verification covers the reported configured inputs;
caller policy must still account for inputs outside that graph, such as
workspace status action artifacts. A context difference withholds a stable verdict
and does not claim a measured direct edit.

## Impact Graph Output

Use `--reportImpactGraph` when a caller applies its own policy to dependency
paths. Supply the same head dependency file used for native distance output:

```bash
bazel-diff get-impacted-targets -w /path/to/workspace -b bazel \
  -sh base_hashes.json -fh final_hashes.json --depEdgesFile deps.json \
  --reportImpactGraph -o impact_graph.json
```

The version 1 JSON contains `targets`, the eligible labels and their target and
package distances, and `paths`, the native changed graph for those outputs.
Each path contains `kind`, `changed`, `direct`, and `roots`. The changed and
direct values are keys in the supplied head dependency file; `roots` maps each
public output label to its graph key. Intermediate nodes remain available when
`--targetType` filters the outputs. Apply a path policy to this adjacency so a
longer allowed path remains available.

`unaffectedRoots` contains only roots whose covered inputs and context are equal
in both verified captures for this configuration, with no positive or MODULE
obligation. An absent label is unknown. A caller may remove an ordinary or
independent candidate only when that label appears here for the job's own
configuration; candidates in other profiles remain eligible.

`ordinary` and `configured` paths use the corresponding hash graph. `shared`
paths use direct changes on configured instances present in both files;
they can select a root first requested at the head without treating enrollment as
a change. An omitted head-only root remains unknown, so callers must retain any
ordinary or independent nomination for it. Keep each build profile's comparison
and dependency file together.

`forced` paths are independent MODULE obligations. Each contains one root at
distance zero and must be handled independently of the supplied adjacency. A
root can also have an ordinary or configured path. For those path kinds, `direct`
records the origins used by native distance calculation, including its existing
distance-zero fallback for an incomplete dependency file.

## Partial Graph Updates

A full `generate-hashes` pays for a `bazel query` over the whole graph even when the change
cannot have altered that graph: editing the body of a source file changes what Bazel builds,
never which targets exist or how they depend on each other. `generate-hashes --partialGraph`
skips that query when it can:

* The hashes describe the workspace's *git tree* rather than the files on disk: the working tree
  as it stands, committed or not, is written as a tree object (an untracked file `.gitignore`
  does not exclude is part of it, an ignored one is not, and neither are the hash files the run
  itself reads and writes: the output, `--baseHashes` and `--depEdgesFile`), and source content
  is read from that tree. A clean working tree yields the commit's own tree. The file records
  the tree's id under `metadata.tree`, and every rule's hashing *recipe* (the digest of
  everything that feeds its hash except source content, plus its ordered source inputs and
  dependencies) under `metadata.partialGraph`. The file always includes every target's type, as
  `--includeTargetType` would.
* With `--baseHashes <file>` naming a file written this way, the recipes it carries are
  re-evaluated against the workspace's tree when `git diff` between the two trees only modifies
  the content of regular files -- no `bazel query`, no Bazel at all. Anything else falls back to a
  full generation: an added, deleted, renamed or type-changed path; a symlink or submodule on
  either side; a change to a file Bazel reads while loading (`BUILD`, `BUILD.bazel`, `*.bzl`,
  `*.scl`, `MODULE.bazel`, the `*.MODULE.bazel` segments it can include, `MODULE.bazel.lock`,
  `WORKSPACE*`, `REPO.bazel`, `VENDOR.bazel`, `*bazelrc`, `.bazelversion`, `.bazelignore`,
  `.bazeliskrc`, `tools/bazel`, `*.BUILD`, `BUILD.*`, `*.patch`, `*.diff`); a file one of
  those module files or a `WORKSPACE` file names by label;
  anything a repository rule read from the workspace while the graph was generated; a
  `--seed-filepaths` file; a path matching `--partialGraphRebuildPattern` (a glob: `*` within a
  path segment, `**` across, a pattern without `/` matches the file name; repeatable); or a base
  whose tree the local clone does not have. A fallback costs speed, never correctness, and the
  log says which path each run took. A modified file no target reads impacts nothing, as it
  would in a full generation.
* The file a derivation writes is byte-identical to the one a full generation under the flag
  writes for the same tree, so derived files are themselves bases for later runs. A base that
  already describes the workspace's tree is written back as is. With `--depEdgesFile` the hash
  file also carries the dependency edges, so a derivation can write them; a base without them
  cannot feed `--depEdgesFile` and forces a full generation.
* Hashes under the flag follow a slightly different formula from the default mode's, so
  `get-impacted-targets` and `explain` refuse a pair of files of which only one carries recipes.
  Not supported together with `--useCquery`, `--alwaysAffectedTags`, `--contentHashPath`,
  `--modified-filepaths` or `--targetType` (a file missing targets cannot be derived from;
  filter in `get-impacted-targets` instead): a derivation reads only the git tree and keys
  recipes by bare label. With `--fineGrainedHashExternalRepos`, the digests of those
  repositories' source files are recorded with the recipes and reused by a derivation, since
  any change that could alter them forces a full generation. The workspace must be the
  repository root, and `--gitPath` names the git binary (default `git`).

A typical CI job hashes the merge base once on the main branch and keeps the file; a pull
request run then needs no Bazel for the common case of a source-only change:

```terminal
bazel-diff generate-hashes -w . -b bazel --partialGraph --baseHashes main_hashes.json pr_hashes.json
bazel-diff get-impacted-targets --startingHashes main_hashes.json --finalHashes pr_hashes.json -o impacted.txt
```

The [query service](#query-service) runs the same derivation server-side behind a cache.

## Build Graph Distance Metrics

`bazel-diff` can optionally compute build graph distance metrics between two revisions. This is
useful for understanding the impact of a change on the build graph. Directly impacted targets are
targets that have had their rule attributes or source file dependencies changed. Indirectly impacted
targets are that are impacted only due to a change in one of their target dependencies.

For each target, the following metrics are computed:

* `target_distance`: The number of dependency hops that it takes to get from an impacted target to a directly impacted target.
* `package_distance`: The number of dependency hops that cross a package boundary to get from an impacted target to a directly impacted target.

Build graph distance metrics can be used by downstream tools to power features such as:

* Only running sanitizers on impacted tests that are in the same package as a directly impacted target.
* Only running large-sized tests that are within a few package hops of a directly impacted target.
* Only running computationally expensive jobs when an impacted target is within a certain distance of a directly impacted target.

To enable this feature, you must generate a dependency mapping on your final revision when computing hashes, then pass it into the `get-impacted-targets` command.

```bash
git checkout BASE_REV
bazel-diff generate-hashes -w /path/to/workspace -b bazel starting_hashes.json

git checkout FINAL_REV
bazel-diff generate-hashes -w /path/to/workspace -b bazel --depEdgesFile deps.json final_hashes.json

bazel-diff get-impacted-targets -w /path/to/workspace -b bazel -sh starting_hashes.json -fh final_hashes.json --depEdgesFile deps.json -o impacted_targets.json
```

This will produce an impacted targets json list with target label, target distance, and package distance:

```text
[
  {"label": "//foo:bar", "targetDistance": 0, "packageDistance": 0},
  {"label": "//foo:baz", "targetDistance": 1, "packageDistance": 0},
  {"label": "//bar:qux", "targetDistance": 1, "packageDistance": 1}
]
```

## Explaining Why a Target Was Impacted

`get-impacted-targets` tells you *that* `//service/a:app` needs rebuilding. It does not tell you
*why* — and a service can be impacted for several reasons at once: it changed itself, a shared
module it depends on changed, or both. `explain` answers that question by attributing the target's
hash change to the upstream target(s) actually responsible, and by showing the dependency path the
change travelled along. See [issue #479](https://github.com/Tinder/bazel-diff/issues/479).

It reads the same three files `get-impacted-targets` consumes — it runs no `bazel query` and needs
no workspace — so it is cheap to run after the fact on a CI machine that only kept the artifacts:

```bash
bazel-diff generate-hashes -w /path/to/workspace -b bazel --depEdgesFile deps.json final_hashes.json

bazel-diff explain \
  -sh starting_hashes.json \
  -fh final_hashes.json \
  -d deps.json \
  --target //service/a:app
```

```text
//service/a:app  [Rule]
IMPACTED (directly -- this target changed on its own)

Root causes: 3

  1. //service/a:app  [Rule]
     the rule's own definition or attributes changed
     0 hops -- this is the queried target itself
     //service/a:app

  2. //service/a:main.py  [SourceFile]
     source file content changed
     1 hop (0 package boundaries crossed)
     //service/a:main.py -> //service/a:app

  3. //common/data:util.py  [SourceFile]
     source file content changed
     3 hops (2 package boundaries crossed)
     //common/data:util.py -> //common:gen_srcs -> //common:lib -> //service/a:app
```

A **root cause** is a target whose *own* hash changed — its `directHash` moved, or it is new in the
final revision. Everything between a root cause and the queried target merely carried the change
downstream. This is the same DIRECT/INDIRECT classification that backs the distance metrics above,
so `explain` and `--depEdgesFile` always agree on which targets are roots.

`--depEdgesFile` is required: attribution is a walk over those edges. Generate it with
`generate-hashes --depEdgesFile` (or, on the query service, fetch it from `GET /dependency_edges`).

### Visualizing the blame graph

`--format dot` and `--format mermaid` emit the blame subgraph — the queried target, the root causes,
and the targets that carried the change between them. Only that subgraph is rendered, never the
whole impacted set, which is what keeps the output readable on a monorepo.

```bash
bazel-diff explain -sh starting_hashes.json -fh final_hashes.json -d deps.json \
  --target //service/a:app --format dot -o why.dot
dot -Tsvg why.dot -o why.svg
```

Edges point in **impact-propagation** direction — root cause at the top, queried target at the
bottom — so reading downward follows the change as it flows in. (This is the reverse of the
`--depEdgesFile` orientation, which maps a label to the deps it consumes.)

`--format mermaid` emits a `flowchart TD` that renders inline in a GitHub comment or PR description,
which is handy for posting "here is why your PR rebuilt these targets" from CI. Each role has its
own border color *and* node shape *and* an explicit role label, so the graph stays readable in
monochrome and for viewers who cannot separate the two hues.

`--format json` gives the same data structurally (root causes, paths, nodes, edges) for feeding
another tool.

### Bounding the output

A target deep in a monorepo can have a great many root causes. Two knobs bound the work, and
neither ever truncates silently — the full count is always reported:

* `--maxRootCauses` (default `25`) reports only the nearest N root causes. `0` means all of them.
* `--maxDepth` (default `-1`, unbounded) stops the search N dependency hops above the queried
  target. When a bound cuts the search short, a warning says so.

## Query Service

`bazel-diff serve` is production ready — it has been validated internally in production CI and is
supported for production use.

Instead of running `generate-hashes` from scratch on every CI invocation, you can run `bazel-diff` as
a long-running HTTP service that answers affectedness queries between two git revisions and caches
the generated hashes per git tree. This is the "bazel-diff as a service" model described in the
[BazelCon talk](https://youtu.be/9Dk7mtIm7_A?t=1875) that inspired this repo (see
[issue #29](https://github.com/Tinder/bazel-diff/issues/29)).

Start the service against a dedicated git clone of your workspace:

```bash
bazel-diff serve \
  --workspacePath /path/to/workspace-clone \
  --bazelPath bazel \
  --cacheDir /var/cache/bazel-diff \
  --port 8080
```

On startup the service performs an initial `git fetch` and only then reports healthy. For each
request it resolves the `from`/`to` revisions, generates (and caches, keyed by the commit's tree hash,
so a rebase, an amended message, or a merge commit that changes no file reuses the entry) the hashes
for each, and reuses the exact same affectedness logic as `get-impacted-targets`. Source files are
hashed from the blob ids git already holds (one `git ls-tree` per revision) rather than by reading
the working tree, so a cold hash costs the `bazel query`, not a read of every file.

Endpoints:

* `GET /health` — returns `200 OK` once the initial fetch has completed, `503` otherwise. A load
  balancer should use this to route only to ready instances. If a fatal git error occurs at startup
  the instance "lame-ducks" itself by continuing to report `503` so the load balancer removes it.
* `GET /impacted_targets?from=<rev>&to=<rev>` — returns the impacted targets as JSON. The optional
  `targetType` parameter (e.g. `&targetType=Rule,SourceFile`) filters by target type. On a server
  that serves several repositories, `repo=<name>` names the one to query (see [Serving several
  repositories](#serving-several-repositories)).

```bash
curl 'http://localhost:8080/impacted_targets?from=main&to=my-feature-branch'
```

```json
{
  "from": "9a1c0e2…",
  "to": "3f7b8d4…",
  "impactedTargets": ["//foo:bar", "//foo:baz"]
}
```

* `POST /impacted_targets` — the same query as a JSON body, which additionally accepts a
  `modifiedFilepaths` list to speed up cold hashing on large repositories. Body fields: `from` and
  `to` (required), `targetType` (optional array), and `modifiedFilepaths` (optional array of
  workspace-relative paths that changed between the two revisions, e.g. from
  `git diff --name-only <from> <to>`). When `modifiedFilepaths` is present the server reads and
  hashes the *content* of only those files on **both** revisions and treats every other source file
  as unchanged, turning an O(all source files) content read into O(changed files) — the same
  optimization as `generate-hashes --modified-filepaths`. The list must be a **superset** of what
  actually changed: a truly-changed file left off it is content-skipped on both sides and its
  impacted targets are missed, so treat the list as a correctness contract. Omit it (or send `[]`)
  for the full-content hash, identical to the GET form. `POST /impacted_targets_with_distances` accepts the same body.

```bash
curl -X POST http://localhost:8080/impacted_targets \
  -H 'Content-Type: application/json' \
  -d '{"from":"main","to":"my-feature-branch","modifiedFilepaths":["foo/BUILD.bazel","foo/bar.py"]}'
```

* `GET /impacted_targets_with_distances?from=<rev>&to=<rev>` — like `/impacted_targets`, but each
  impacted target is annotated with its build-graph distance metrics: `targetDistance` (the number of
  dependency hops to the nearest directly-changed target) and `packageDistance` (how many of those
  hops cross a package boundary). Directly-changed targets sit at distance `0`. Requires the server
  to have been started with `--trackDeps` (see below); otherwise this endpoint returns `400`. The
  same optional `targetType` filter applies.

```bash
curl 'http://localhost:8080/impacted_targets_with_distances?from=main&to=my-feature-branch'
```

```json
{
  "from": "9a1c0e2…",
  "to": "3f7b8d4…",
  "impactedTargets": [
    {"label": "//foo:bar", "targetDistance": 0, "packageDistance": 0},
    {"label": "//foo:baz", "targetDistance": 1, "packageDistance": 1}
  ]
}
```

* `GET /dependency_edges?from=<rev>&to=<rev>` — returns the generate-hashes dependency-edge graph
  for the **`to` revision**, byte-compatible with `generate-hashes --depEdgesFile`. The body is a JSON
  object mapping each label to its direct deps — **not** the per-target distance summary from
  `/impacted_targets_with_distances`, and not wrapped in `from`/`to`/`impactedTargets`. Requires
  `--trackDeps`; otherwise this endpoint returns `400`. `profile=true` is accepted and ignored so
  clients can reuse the same query string as the other endpoints. The graph is always the full
  (unscoped) map; `modifiedFilepaths` on POST does not shrink it.

```bash
curl 'http://localhost:8080/dependency_edges?from=main&to=my-feature-branch'
```

```json
{
  "//foo:bar": ["//foo:lib", "//bar:baz"]
}
```

* `GET /metrics` — returns a JSON snapshot of the instance so callers and monitoring can see its
  identity, liveness, and cache size usage without scraping logs. Unlike the query endpoints it is
  never gated on readiness, so it still responds on an un-ready or lame-ducked instance (the `ready`
  field reports the current state). The `cache` size fields are populated for the local-disk backend
  and are `null` for a backend whose size is not cheaply knowable in-process. `activeQueries` counts
  the queries accepted and not yet finished (queued, running, or abandoned by a client that stopped
  waiting), and `workspaceBusy` is `true` while any operation holds `--workspacePath` (a query's
  checkout and `bazel query`, or a startup warmup). A tool that shares the checkout with the server
  should wait for `workspaceBusy` to be `false` before touching it. `repositories` breaks the
  per-workspace figures down by repository (see [Serving several
  repositories](#serving-several-repositories)).

```bash
curl 'http://localhost:8080/metrics'
```

```json
{
  "version": "31.4.0",
  "uptimeSeconds": 3600,
  "ready": true,
  "activeQueries": 1,
  "workspaceBusy": true,
  "gitEngine": "subprocess",
  "trackDeps": false,
  "repositories": {"default": {"workspace": "/path/to/workspace-clone", "ready": true, "activeQueries": 1, "workspaceBusy": true, "partialGraph": {"derived": 0, "fullGenerations": 0}, "untrackedPackages": {"rejections": 0}}},
  "cache": {"directory": "/var/cache/bazel-diff", "remote": "s3://my-bucket/bazel-diff/", "entries": 128, "sizeBytes": 4823913, "sizeHuman": "4.6 MB", "memory": {"entries": 2, "sizeBytes": 75374, "maxBytes": 536870912}},
  "jvm": {"usedBytes": 123456789, "maxBytes": 2147483648}
}
```

### OpenTelemetry

`serve` and `serve-multi` can export logs, metrics, and traces to an OpenTelemetry Collector over
OTLP/HTTP with protobuf (typically port 4318). Export is off unless an endpoint is configured.
Existing stderr diagnostics and the `/metrics` and `/metrics/prometheus` endpoints are unchanged.

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 \
OTEL_SERVICE_NAME=bazel-diff \
  bazel-diff serve --workspacePath /path/to/workspace-clone --cacheDir /var/cache/bazel-diff
```

A shared endpoint enables all three signals and appends `/v1/traces`, `/v1/metrics`, and `/v1/logs`.
To enable only selected signals or override their destinations, set
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`, or
`OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` to the full signal URL. If set, the shared or per-signal
`_PROTOCOL` must be `http/protobuf`. The exporter also supports the standard OTLP `_HEADERS` and
`_TIMEOUT` variables. Set `OTEL_RESOURCE_ATTRIBUTES` to attach resource attributes,
`OTEL_METRIC_EXPORT_INTERVAL` to adjust metric export frequency (milliseconds), or
`OTEL_SDK_DISABLED=true` to turn export off.

- **Logs:** service lifecycle, startup failures, query timeouts, and request outcomes. Successful
  health and metrics probes do not emit request logs.
- **Metrics:** HTTP request counts and duration by method, matched route, and status, plus
  per-repository readiness, active queries, and workspace occupancy.
- **Traces:** HTTP server spans continue incoming W3C `traceparent`/`tracestate` context. Query spans
  break out workspace wait, revision resolution, and hash retrieval (including cache hits).
  Request logs include trace and span IDs when tracing is enabled.

Telemetry does not include raw URLs, query parameters, request bodies, or subprocess output.
When export is enabled, Ctrl-C (or SIGTERM on Unix) stops accepting requests and flushes completed
telemetry. In-flight requests are not guaranteed to finish before exit.

### Serving several repositories

One instance can answer for several git clones. `bazel-diff serve-multi` takes every `serve`
flag except `--workspacePath`, which `--repo NAME=PATH` (repeatable) replaces, and a request
addresses one repository with `repo=NAME`: a query-string parameter on `GET` and `POST`, or a
`repo` field in the `POST` body, which wins over the query string.

```bash
bazel-diff serve-multi \
  --repo app=/clones/app \
  --repo lib=/clones/lib \
  --cacheDir /var/cache/bazel-diff \
  --port 8080

curl 'http://localhost:8080/impacted_targets?repo=lib&from=main&to=my-feature-branch'
```

* Every repository shares the hashing flags (`--bazelPath`, `--bazelStartupOptions`,
  `--trackDeps`, `--partialGraph`, ...), the cache (local disk, memory and the shared tier) and
  the port. A cache entry is keyed by the git tree and the hashing configuration, never by the
  clone it came from, so two clones that hold the same tree share one entry, and the cache a
  single-repository instance built stays valid.
* Each repository has its own working tree, git, Bazel server, workspace lock and readiness, so
  queries against different repositories run concurrently, while queries against the same
  repository are serialised as before. Size the instance for that many Bazel servers at once.
* A request that names no `repo` is answered when the server serves exactly one repository and
  refused with `400` otherwise; an unknown name is `404`. Either error lists the repositories
  served. `serve` serves its one `--workspacePath` repository under the name `default`.
* `--warmupRevision` warms every repository; a revision one clone lacks logs a warning for that
  repository and does not stop the others.
* `/health` reports `200` only once every repository's initial fetch succeeded, so a load
  balancer never routes to an instance that can answer for some of its repositories but not
  all. `/metrics` reports each repository under `repositories` with its own `ready`,
  `activeQueries`, `workspaceBusy` and partial-graph counts, while the top-level fields
  aggregate over all of them (`activeQueries` summed, `workspaceBusy` when any workspace is
  held).

### Shared S3 cache for multi-instance deployments

A single instance caches hashes on local disk only. When you run several replicas behind a load
balancer (e.g. a Kubernetes Deployment behind a Service, with the readiness probe on `/health`),
give them a shared S3 cache tier so a revision is cold-hashed once fleet-wide instead of once per
pod:

```bash
bazel-diff serve \
  --workspacePath /path/to/workspace-clone \
  --cacheDir /var/cache/bazel-diff \
  --s3Bucket my-hash-cache-bucket \
  --s3Prefix bazel-diff/my-repo
```

With `--s3Bucket` set the cache becomes two-tiered: reads check local disk first and fall back to
the bucket (backfilling local disk on a hit), and every generated entry is published to both, so
any replica can serve a revision another replica already hashed. Entries are published
gzip-compressed as `<key>.json.gz`, 2-3x smaller than the JSON a replica keeps on local disk; a
read tries the compressed object first and falls back to the plain `<key>.json` an older release
wrote, so a mixed fleet keeps sharing entries during an upgrade. Credentials and region resolve
through the standard AWS default provider chains (environment variables, profile, IRSA web
identity on EKS, IMDS), or pin the region with `--s3Region`. `--s3Endpoint` plus
`--s3ForcePathStyle` point the client at an S3-compatible store (MinIO, LocalStack) for local
testing.

S3-compatible stores that serve STS themselves (MinIO, SeaweedFS) can take a web identity token
too, such as a Kubernetes ServiceAccount token. Set `--s3StsEndpoint` (or `AWS_ENDPOINT_URL_STS`)
along with `AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE`, and `serve` sends
`AssumeRoleWithWebIdentity` to that endpoint instead of `sts.amazonaws.com`. It renews the session
five minutes before it expires, re-reading the token file each time, since kubelet rotates
projected tokens. `AWS_ROLE_SESSION_NAME` names the session (default `bazel-diff`).

S3 errors never fail a request: a failed read is treated as a cache miss (the revision is
regenerated — slower, but correct) and a failed write leaves the entry local-only, so an S3 outage
degrades throughput rather than availability. Concurrent replicas racing to hash the same
revision are also harmless — entries are deterministic per key, so last-write-wins over identical
content. The `--cacheMax*` pruning flags bound the *local* tier only; bound the bucket with an S3
lifecycle policy instead.

### Shared GCS cache

A Google Cloud Storage bucket can serve as the shared tier instead of S3 when the service runs on
Google Cloud. It behaves exactly like the S3 tier above — local disk first, GCS on a local miss
(backfilling disk on a hit), every generated entry published to both, and every GCS failure
degraded to a miss or a local-only write — and the shared-tier backends are mutually exclusive.

```bash
bazel-diff serve \
  --workspacePath /path/to/workspace-clone \
  --cacheDir /var/cache/bazel-diff \
  --gcsBucket my-hash-cache-bucket \
  --gcsPrefix bazel-diff/my-repo
```

Entries live at `gs://<gcsBucket>/<gcsPrefix>/<key>.json.gz` (gzip-compressed, with the same
fallback read of a plain `<key>.json` as the other tiers) and are read and written through the
JSON API at `storage.googleapis.com`. `/metrics` reports the tier as that `gs://` location.

* **Credentials.** The service uses
  [Application Default Credentials](https://cloud.google.com/docs/authentication/application-default-credentials):
  `GOOGLE_APPLICATION_CREDENTIALS` pointing at a service-account key file, the credentials
  `gcloud auth application-default login` stores, or the metadata server on GCE and GKE
  (Workload Identity). They are resolved once at startup, so a misconfigured environment fails
  fast. No HMAC keys or AWS settings are involved.
* **Permissions.** The account needs `storage.objects.get` and `storage.objects.create` on the
  bucket, plus `storage.objects.delete` so a replica can overwrite an entry another replica
  already published (`roles/storage.objectUser` grants all three).
* **Retention.** The `--cacheMax*` flags prune local disk only; bound the bucket with a GCS
  lifecycle rule.

CI exercises the GCS backend against a mock HTTP server only; it has not been validated against a
real bucket by this repository's CI.

### Shared Sonatype Nexus cache

If your organization already runs [Sonatype Nexus Repository](https://www.sonatype.com/products/sonatype-nexus-repository),
a *raw (hosted)* repository can serve as the shared tier instead of S3. It behaves exactly like
the S3 tier above — local disk first, Nexus on a local miss (backfilling disk on a hit), every
generated entry published to both, and every Nexus failure degraded to a miss or a local-only
write — and the two are mutually exclusive.

```bash
export BAZEL_DIFF_NEXUS_PASSWORD=...   # password, or a Nexus user token's pass code
bazel-diff serve \
  --workspacePath /path/to/workspace-clone \
  --cacheDir /var/cache/bazel-diff \
  --nexusUrl https://nexus.example.com \
  --nexusRepository bazel-diff-cache \
  --nexusPrefix my-repo \
  --nexusUsername bazel-diff-svc
```

Entries live at `<nexusUrl>/repository/<nexusRepository>/<nexusPrefix>/<key>.json.gz`
(gzip-compressed, with a fallback read of the plain `<key>.json` an older release wrote) and are
read and written with plain `GET`/`PUT` against Nexus's raw content API. Include any context path Nexus
is served under in `--nexusUrl` (e.g. `https://example.com/nexus`).

* **Repository setup.** Create a *raw (hosted)* repository and set its *Deployment policy* to
  **Allow redeploy**: replicas that race on the same revision each publish (identical) content,
  and Nexus answers a redeploy under "Disable redeploy" with `400`, which is logged as a failed
  write. A raw *group* or *proxy* repository cannot accept writes.
* **Credentials.** `--nexusUsername` (or `BAZEL_DIFF_NEXUS_USERNAME`) and the
  `BAZEL_DIFF_NEXUS_PASSWORD` environment variable are sent as HTTP basic auth; set both, or
  neither for a repository that allows anonymous access. The password is deliberately
  environment-only so it never appears in a process listing, and credentials embedded in
  `--nexusUrl` are rejected. A Nexus [user token](https://help.sonatype.com/en/user-tokens.html)
  works too: pass its name code as the username and pass code as the password. The account needs
  `nx-repository-view-raw-<repository>-read`, `-add` and `-edit` privileges.
* **TLS.** Public CAs are trusted out of the box. For a Nexus behind an internal CA, point
  `--nexusCaCert` at a PEM bundle of the extra roots to trust.
* **Redirects are not followed**, so basic-auth credentials are never replayed to another host;
  point `--nexusUrl` at the final `https://` address rather than one that redirects to it.
* **Retention.** As with S3, `--cacheMax*` bounds the local tier only. Bound the repository with a
  Nexus *cleanup policy* (e.g. by component age or last-downloaded date) attached to it.

Notes and operational guidance:

* Distance metrics (`/impacted_targets_with_distances`) and the generate-hashes graph
  (`/dependency_edges`) require the dependency-edge graph, which is
  only tracked when the server is started with `--trackDeps`. Tracking deps grows each cached hash
  entry, so it is opt-in. The flag is folded into the cache key, so enabling or disabling it never
  reuses a previously cached entry of the other kind. This mirrors the `generate-hashes --depEdgesFile`
  / `get-impacted-targets --depEdgesFile` flow used by the CLI.

* Workspace cleanup is opt-in for `serve` and `serve-multi`. With `--cleanWorkspace`, the server
  runs `git clean -fdx` before every checkout, even when HEAD already matches the revision.
  This deletes untracked and ignored files, so use a dedicated workspace and keep caches outside
  it. The configured `--seed-filepaths` list and the seed files it names are preserved automatically.
  Preserve other files with `--cleanWorkspaceExclude MODULE.bazel.lock,local.bazelrc`.
  The comma-separated entries are exact workspace-relative file paths, not glob patterns;
  absolute paths, parent traversal and empty entries are rejected. The option requires
  `--cleanWorkspace` and applies to each workspace in multi-repository mode.
  Exclusions protect files from cleanup, not from changes made by checkout.
  Nested Git repositories are not forcibly removed. Without `--cleanWorkspace`, and for
  one-shot CLI commands, cleanup is not performed.

* Working-tree integrity is checked on every full generation. Without cleanup, an untracked
  `BUILD` file left behind by an earlier run can
  be loaded by `bazel query` at every revision and its targets cached under revisions that do not
  contain them -- and reported as impacted to consumers whose checkout has no such package. After
  the query, every main-repository package it returned must have its `BUILD` or `BUILD.bazel` in
  the revision's git tree (packages below a tracked symlink or a submodule are not checked);
  otherwise the request fails, the error names the packages, and nothing is cached.
  `--allowUntrackedPackages` turns that into a warning for workspaces that generate `BUILD` files
  outside git. Use `--allowUntrackedPackages=//generated,//other` to allow only those exact
  packages; other untracked packages still cause a rejection. `/metrics` counts rejections under
  `untrackedPackages`.

* Dependency fingerprinting (`--dependencyFingerprint`) is opt-in. When enabled, every generated
  cache entry records a fingerprint of the workspace's external-dependency state (the bzlmod module
  graph and the resolved repository definitions, via `bazel mod`), and a cached entry -- local or
  shared tier -- is only served when that fingerprint still matches the checked-out revision; entries
  without a fingerprint, or with a stale one, are regenerated. This catches hashes that went stale
  because an external repository changed underneath an unchanged commit, at the cost of a checkout
  and a `bazel mod` round trip on every cache lookup. It is off by default, in which case a cache
  entry is trusted on its key alone and the fingerprint is neither computed nor stored. The flag is
  not part of the cache key: a guarded server rewrites unguarded entries with a fingerprint as it
  regenerates them, and an unguarded server serves guarded entries as-is.

* Partial graph updates (`--partialGraph`) are opt-in. A full generation pays for a `bazel query`
  over the whole graph even when the change cannot have altered that graph: editing the body of a
  source file changes what Bazel builds, never which targets exist or how they depend on each
  other. With the flag on, every generated entry also records a hashing *recipe* per target (the
  digest of everything that feeds its hash except source content, plus its ordered source inputs
  and dependencies), and a request whose `to` revision is not cached is answered by re-evaluating
  the cached `from` entry's recipes against `git ls-tree` of `to` -- no checkout, no `bazel query`
  -- when `git diff` between the two only modifies the content of regular files. Anything else
  falls back to a full generation: an added, deleted, renamed or type-changed path; a symlink or
  submodule on either side; a change to a file Bazel reads while loading (`BUILD`, `BUILD.bazel`,
  `*.bzl`, `*.scl`, `MODULE.bazel`, the `*.MODULE.bazel` segments it can include,
  `MODULE.bazel.lock`, `WORKSPACE*`, `REPO.bazel`, `VENDOR.bazel`, `*bazelrc`, `.bazelversion`,
  `.bazelignore`, `.bazeliskrc`, `tools/bazel`, `*.BUILD`, `BUILD.*`, `*.patch`, `*.diff`); a
  file one of those module files or a `WORKSPACE` file names by label (a requirements or lock
  file a module extension reads); anything a repository rule
  read from the workspace while the graph was generated (the root of a `local_repository` or
  `local_path_override`, the files its attributes name, and the files Bazel's repository marker
  files record as read), which every entry records; a `--seed-filepaths` file; or
  a path matching `--partialGraphRebuildPattern` (a glob: `*` within a path segment, `**` across,
  a pattern without `/` matches the file name; repeatable). A fallback costs speed, never
  correctness. A modified file no target reads impacts nothing, as it would in a full generation.
  The entry a derivation writes is byte-identical to the one a full generation under the flag
  writes for the same revision, so derived entries are themselves bases for later derivations and
  are shared through the S3 or Nexus tier like any other. Hashes under the flag follow a slightly
  different formula from the default mode's, so the flag is part of the cache key and entries of
  the two modes are never compared with one another. The profile reports how an entry was
  produced (`generation.mode` is `derived` or `full`, with `partialFallbackReason`, `changedSources`,
  `unmatchedPaths`, `classifyMillis` and `deriveMillis`), `/metrics` counts both under
  `partialGraph`, and the server log says which path each generation took. Not supported together
  with `--useCquery` or `--alwaysAffectedTags` (the server refuses to start): a derivation reads
  only the git tree and the recorded external source digests, and keys recipes by bare label. The
  nightly [`partial-graph-bench`](.github/workflows/partial-graph-bench.yml) workflow checks the
  mode's speed and its exact agreement with the default mode (see `tools/perf/README.md`). The
  one-shot `generate-hashes --partialGraph` writes the same entries (see [Partial Graph
  Updates](#partial-graph-updates)).

* The service checks out revisions inside `--workspacePath`, so point it at a dedicated clone, not a
  working tree you edit. All workspace-mutating work (git checkout + `bazel query`) is serialized,
  so a single instance answers one cold query at a time; the per-SHA cache absorbs the rest.
* `--requestTimeout <seconds>` (default `0`, no limit) bounds how long a query may run. A query that
  exceeds it is cancelled, not merely abandoned: its `git` and `bazel` subprocesses are killed, the
  hashes it had not finished generating are not written to the local or shared cache, and the `504`
  is sent only after the query has released the workspace. The `504` body reports `cancelled`
  (`true` once the query has stopped; `false` only if it was still winding down a minute later, in
  which case `/metrics` `activeQueries` reports when it is done) and `workspaceBusy` (whether
  another operation holds the workspace at that moment). A client that enforces its own deadline
  instead cannot cancel the server-side work: it keeps running to completion, so poll `/metrics` for
  `workspaceBusy` before reusing the checkout, or prefer `--requestTimeout`. A killed `git checkout`
  can leave the clone mid-switch; the next query repairs it with `git checkout --force`.
* Git operations (fetch and checkout) shell out to the `git` binary at `--gitPath` (default `git`
  on the `PATH`), so a `git` binary must be available on the host. The working tree is checked out
  on disk for `bazel query` to read. Because native git performs every fetch, all clone shapes are
  supported -- including shallow (`--depth`) and partial (`--filter=blob:none`) clones, whose thin
  packs are delta-compressed against objects the clone does not have.
* Hashes are cached on local disk via `--cacheDir` and survive restarts. Left unbounded the cache
  grows by one entry per distinct tree hashed, so a long-running server can bound it with any
  combination of `--cacheMaxAge` (expire entries not read or written within a window, e.g. `7d`),
  `--cacheMaxEntries`, and `--cacheMaxSize` (e.g. `10GB`, `500MB`, or a bare byte count). A background
  sweeper enforces the limits once at startup and then every `--cachePruneInterval` (default `1h`),
  evicting least-recently-used entries first — a cache hit refreshes an entry's recency, so revisions
  under active query are not expired out from under live traffic. With no `--cacheMax*` flag set the
  cache is never pruned (the previous behavior). The `--cacheMax*` flags always bound the local-disk
  tier only; the shared S3 or Nexus tier (see above) manages its own retention via a bucket
  lifecycle policy or a Nexus cleanup policy.
* Parsed entries are also kept in memory, least recently used out first, within `--cacheMemoryMax`
  (default `512MB`; `0` disables the tier). Nearly every request shares its `from` revision with
  the previous one, and reading and parsing a large entry costs seconds, so a repeated revision
  skips the disk read and the JSON parse entirely. The budget counts each entry's serialized size,
  a proxy for its heap footprint, and `/metrics` reports the tier under `cache.memory`.
* Query-affecting flags (`--useCquery`, `--fineGrainedHashExternalRepos`, etc.) mirror
  `generate-hashes`, and are folded into the cache key so a server started with different flags never
  serves another configuration's cached hashes.
* `modifiedFilepaths` (POST only) is scoped per request, not a server flag. A scoped hash of a
  revision is only comparable to another revision hashed with the *same* set, so cached scoped
  entries are keyed by `<tree>.<fingerprint>.<digest-of-the-set>` — never mixed with, or served in
  place of, the full-content `<tree>.<fingerprint>` entry. Scoped entries read the listed files from
  disk; only the full-content entry is seeded from git blob ids. The trade-off: on the scoped path the
  shared-base full-hash cache is not reused (each distinct changed-set re-hashes the base), but each
  such hash is cheaper because it skips reading unchanged files. The extra entries are bounded by the
  same LRU `--cacheMax*` pruning as everything else.
* Containerization and multi-instance deployment manifests are not yet included; the shared S3
  or Nexus cache tier above is the building block for running replicas behind a load balancer.

<!-- BEGIN_SECTION: cli-help -->
## CLI Interface

`bazel-diff` Command

```terminal
Writes impacted targets between two Bazel graph hash files

Usage: bazel-diff [OPTIONS] <COMMAND>

Commands:
  generate-hashes       Write canonical hashes for Bazel targets in a workspace
  get-impacted-targets  Compare two hash files and report impacted targets
  explain               Explain why a target was impacted: the upstream target(s) whose own hash changed, and the dependency path from each down to the queried target. Renders as text, JSON, Graphviz DOT, or a Mermaid flowchart.
  warmup                Warm Bazel and write snapshot hashes and fingerprint metadata
  fingerprint           Compute the snapshot/cache fingerprint for the current workspace
  serve                 Run the HTTP impacted-target query service
  serve-multi           Run the HTTP impacted-target query service for several repositories at once
  help                  Print this message or the help of the given subcommand(s)

Options:
  -v, --verbose  
  -h, --help     Print help
  -V, --version  Print version
```

### `generate-hashes` command

```terminal
Write canonical hashes for Bazel targets in a workspace

Usage: bazel-diff generate-hashes [OPTIONS] --workspacePath <WORKSPACE_PATH> [OUTPUT_PATH]

Arguments:
  [OUTPUT_PATH]  

Options:
  -v, --verbose
          
  -w, --workspacePath <WORKSPACE_PATH>
          Path to the Bazel workspace
  -b, --bazelPath <BAZEL_PATH>
          Path to the Bazel or Bazelisk executable [default: bazel]
  -s, --seed-filepaths <SEED_FILEPATHS>
          File containing workspace-relative paths whose contents seed every target hash
      --bazelStartupOptions <BAZEL_STARTUP_OPTIONS>
          Additional space-separated Bazel startup options
      --bazelCommandOptions <BAZEL_COMMAND_OPTIONS>
          Additional space-separated `bazel query` options
      --cqueryCommandOptions <CQUERY_COMMAND_OPTIONS>
          Additional space-separated `bazel cquery` options
      --fineGrainedHashExternalRepos <FINE_GRAINED_HASH_EXTERNAL_REPOS>
          
      --fineGrainedHashExternalReposFile <FINE_GRAINED_HASH_EXTERNAL_REPOS_FILE>
          
      --labelOnlyModuleExtensions <LABEL_ONLY_MODULE_EXTENSIONS>
          Module extensions (`@rules_rs//rs:extensions.bzl%crate`) whose repositories are used only through labels, never by resolving a toolchain from one of them. The module that owns such an extension then does not stand in for its repositories, so a lockfile bump impacts only the targets that depend on the bumped repository
      --isolatedDependencyRoot <ISOLATED_DEPENDENCY_ROOT>
          Assert that consumers outside this root-isolated usage reach it through ordinary target inputs or BUILD loads. The named root import must cover every generated repository. Keep the whole usage on each such consumer
      --followAliasesOutOfFineGrainedRepos[=<FOLLOW_ALIASES_OUT_OF_FINE_GRAINED_REPOS>]
          Follow aliases in fine-grained repositories into repositories that are not fine-grained, loading the destinations and their dependencies so an edit there impacts the aliases' consumers. Set to false when the destinations are many large repositories whose definitions pin their content, such as the wheel repositories behind `rules_python` pip hubs: they are then hashed through their repository definitions and never fetched [default: true] [possible values: true, false]
      --useModShowToolchains[=<USE_MOD_SHOW_TOOLCHAINS>]
          Discover registered toolchains with `bazel mod show_toolchains` during fine-grained external hashing. Disabling this can miss changes to toolchain inputs or registration order [default: true] [possible values: true, false]
      --useCquery[=<USE_CQUERY>]
          [default: false] [possible values: true, false]
      --cqueryRootExpression <CQUERY_ROOT_EXPRESSION>
          Hash and report the configured top-level targets in this expression
      --cqueryRootExpressionFile <CQUERY_ROOT_EXPRESSION_FILE>
          Read the configured root expression from this file
      --cqueryExpression <CQUERY_EXPRESSION>
          
  -k, --keep_going[=<KEEP_GOING>]
          [default: false] [possible values: true, false]
      --ignoredRuleHashingAttributes <IGNORED_RULE_HASHING_ATTRIBUTES>
          
      --excludeExternalTargets[=<EXCLUDE_EXTERNAL_TARGETS>]
          [default: false] [possible values: true, false]
      --excludeTargetsQuery <EXCLUDE_TARGETS_QUERY>
          
      --alwaysAffectedTags <ALWAYS_AFFECTED_TAGS>
          
      --contentHashPath <CONTENT_HASH_PATH>
          
      --includeTargetType[=<INCLUDE_TARGET_TYPE>]
          [default: false] [possible values: true, false]
      --targetType <TARGET_TYPE>
          
  -d, --depEdgesFile <DEP_EDGES_FILE>
          
  -m, --modified-filepaths <MODIFIED_FILEPATHS>
          
      --partialGraph[=<PARTIAL_GRAPH>]
          Opt-in: hash the workspace's git tree (the working tree as it is, committed or not) and record every rule's hashing recipe, so a later run can derive a revision's hashes from this file with --baseHashes and no `bazel query` when the diff between the two only edits regular source files. The file always includes target types. Incompatible with --useCquery, --alwaysAffectedTags, --contentHashPath, --modified-filepaths and --targetType [default: false] [possible values: true, false]
      --partialGraphRebuildPattern <PARTIAL_GRAPH_REBUILD_PATTERNS>
          Glob (`*` within a path segment, `**` across, a pattern without `/` matches the file name) of workspace paths whose change always forces a full generation under --partialGraph
      --baseHashes <BASE_HASHES>
          A hash file written with --partialGraph to derive this revision's hashes from, when the diff between its tree and the workspace's allows it; otherwise a full generation runs
      --gitPath <GIT_PATH>
          Path to the git executable --partialGraph reads the workspace's tree with [default: git]
      --includeToolchainInputs
          Preserve observed native declaration bindings and, with -d, ordinary type references
      --verifyConfiguredRoots
          Verify configured hash input coverage using a fresh full dependency query
  -h, --help
          Print help
  -V, --version
          Print version
```

### `get-impacted-targets` command

```terminal
Compare two hash files and report impacted targets

Usage: bazel-diff get-impacted-targets [OPTIONS] --startingHashes <STARTING_HASHES> --finalHashes <FINAL_HASHES>

Options:
      --startingHashes <STARTING_HASHES>
          
  -v, --verbose
          
      --finalHashes <FINAL_HASHES>
          
  -d, --depEdgesFile <DEP_EDGES_FILE>
          
      --reportImpactGraph
          Include the native changed graph and origins for downstream path policies
      --targetType <TARGET_TYPE>
          
  -o, --output <OUTPUT>
          
  -w, --workspacePath <WORKSPACE_PATH>
          Directory from which to run Bazel queries; defaults to the current directory [default: .]
  -b, --bazelPath <BAZEL_PATH>
          [default: bazel]
      --bazelStartupOptions <BAZEL_STARTUP_OPTIONS>
          
      --noBazelrc[=<NO_BAZELRC>]
          [default: false] [possible values: true, false]
      --excludeExternalTargets[=<EXCLUDE_EXTERNAL_TARGETS>]
          [possible values: true, false]
      --toolchainCandidatesFile <TOOLCHAIN_CANDIDATES_FILE>
          Write positive toolchain reader observations. Absence cannot exclude a scheduled target
  -h, --help
          Print help
  -V, --version
          Print version
```

### `explain` command

```terminal
Explain why a target was impacted: the upstream target(s) whose own hash changed, and the dependency path from each down to the queried target. Renders as text, JSON, Graphviz DOT, or a Mermaid flowchart.

Usage: bazel-diff explain [OPTIONS] --startingHashes <STARTING_HASHES> --finalHashes <FINAL_HASHES> --depEdgesFile <DEP_EDGES_FILE> --target <TARGET>

Options:
      --startingHashes <STARTING_HASHES>
          The JSON file of target hashes for the initial revision, from `generate-hashes`

  -v, --verbose
          

      --finalHashes <FINAL_HASHES>
          The JSON file of target hashes for the final revision, from `generate-hashes`

  -d, --depEdgesFile <DEP_EDGES_FILE>
          The dependency-edges file written by `generate-hashes --depEdgesFile`. Required: attribution is a walk over these edges

  -t, --target <TARGET>
          The impacted Bazel label to explain, e.g. '//service/a:app'

  -f, --format <FORMAT>
          Output format

          Possible values:
          - text
          - json
          - dot:     A Graphviz node-link graph of the blame subgraph, edges from root cause to queried target
          - mermaid: A Mermaid `flowchart TD` of the same graph
          
          [default: text]

  -o, --output <OUTPUT>
          Filepath to write the explanation to. Defaults to STDOUT

      --maxRootCauses <MAX_ROOT_CAUSES>
          Report at most this many root causes, nearest first. The full count is always reported alongside. 0 means no limit
          
          [default: 25]

      --maxDepth <MAX_DEPTH>
          Stop searching this many dependency hops above the queried target. Root causes further upstream are then not reported (a warning is printed). -1 means no bound
          
          [default: -1]

  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version
```

### `serve` command

```terminal
Run the HTTP impacted-target query service

Usage: bazel-diff serve [OPTIONS] --workspacePath <WORKSPACE_PATH> --cacheDir <CACHE_DIR>

Options:
  -v, --verbose
          
  -w, --workspacePath <WORKSPACE_PATH>
          Path to the Bazel workspace
  -b, --bazelPath <BAZEL_PATH>
          Path to the Bazel or Bazelisk executable [default: bazel]
  -s, --seed-filepaths <SEED_FILEPATHS>
          File containing workspace-relative paths whose contents seed every target hash
      --bazelStartupOptions <BAZEL_STARTUP_OPTIONS>
          Additional space-separated Bazel startup options
      --bazelCommandOptions <BAZEL_COMMAND_OPTIONS>
          Additional space-separated `bazel query` options
      --cqueryCommandOptions <CQUERY_COMMAND_OPTIONS>
          Additional space-separated `bazel cquery` options
      --fineGrainedHashExternalRepos <FINE_GRAINED_HASH_EXTERNAL_REPOS>
          
      --fineGrainedHashExternalReposFile <FINE_GRAINED_HASH_EXTERNAL_REPOS_FILE>
          
      --labelOnlyModuleExtensions <LABEL_ONLY_MODULE_EXTENSIONS>
          Module extensions (`@rules_rs//rs:extensions.bzl%crate`) whose repositories are used only through labels, never by resolving a toolchain from one of them. The module that owns such an extension then does not stand in for its repositories, so a lockfile bump impacts only the targets that depend on the bumped repository
      --isolatedDependencyRoot <ISOLATED_DEPENDENCY_ROOT>
          Assert that consumers outside this root-isolated usage reach it through ordinary target inputs or BUILD loads. The named root import must cover every generated repository. Keep the whole usage on each such consumer
      --followAliasesOutOfFineGrainedRepos[=<FOLLOW_ALIASES_OUT_OF_FINE_GRAINED_REPOS>]
          Follow aliases in fine-grained repositories into repositories that are not fine-grained, loading the destinations and their dependencies so an edit there impacts the aliases' consumers. Set to false when the destinations are many large repositories whose definitions pin their content, such as the wheel repositories behind `rules_python` pip hubs: they are then hashed through their repository definitions and never fetched [default: true] [possible values: true, false]
      --useModShowToolchains[=<USE_MOD_SHOW_TOOLCHAINS>]
          Discover registered toolchains with `bazel mod show_toolchains` during fine-grained external hashing. Disabling this can miss changes to toolchain inputs or registration order [default: true] [possible values: true, false]
      --useCquery[=<USE_CQUERY>]
          [default: false] [possible values: true, false]
      --cqueryRootExpression <CQUERY_ROOT_EXPRESSION>
          Hash and report the configured top-level targets in this expression
      --cqueryRootExpressionFile <CQUERY_ROOT_EXPRESSION_FILE>
          Read the configured root expression from this file
      --cqueryExpression <CQUERY_EXPRESSION>
          
  -k, --keep_going[=<KEEP_GOING>]
          [default: false] [possible values: true, false]
      --ignoredRuleHashingAttributes <IGNORED_RULE_HASHING_ATTRIBUTES>
          
      --excludeExternalTargets[=<EXCLUDE_EXTERNAL_TARGETS>]
          [default: false] [possible values: true, false]
      --excludeTargetsQuery <EXCLUDE_TARGETS_QUERY>
          
      --alwaysAffectedTags <ALWAYS_AFFECTED_TAGS>
          
      --gitPath <GIT_PATH>
          [default: git]
      --cleanWorkspace
          Remove untracked and ignored files before checkout; configured seeds are preserved
      --cleanWorkspaceExclude <CLEAN_WORKSPACE_EXCLUDE>
          Exact workspace-relative files to preserve during cleanup, separated by commas
      --port <PORT>
          [default: 8080]
      --requestTimeout <REQUEST_TIMEOUT>
          [default: 0]
      --computeSlotDemandAvgWindow <COMPUTE_SLOT_DEMAND_AVG_WINDOW>
          Enable Prometheus workspace demand tracking with this rolling window (e.g. 5s)
      --cacheDir <CACHE_DIR>
          
      --trackDeps[=<TRACK_DEPS>]
          [default: false] [possible values: true, false]
      --dependencyFingerprint[=<DEPENDENCY_FINGERPRINT>]
          Opt-in: only serve cached entries whose external-dependency fingerprint still matches [default: false] [possible values: true, false]
      --partialGraph[=<PARTIAL_GRAPH>]
          Opt-in: derive a revision's hashes from the cached `from` entry without a `bazel query` when the diff between them only edits regular source files; every entry then also records the hashing recipes that makes possible. Incompatible with --useCquery and --alwaysAffectedTags [default: false] [possible values: true, false]
      --partialGraphRebuildPattern <PARTIAL_GRAPH_REBUILD_PATTERNS>
          Glob (`*` within a path segment, `**` across, a pattern without `/` matches the file name) of workspace paths whose change always forces a full generation under --partialGraph
      --allowUntrackedPackages[=<ALLOW_UNTRACKED_PACKAGES>]
          Allow all untracked packages, or only the comma-separated package labels provided
      --no-initial-fetch
          
      --warmupRevision <WARMUP_REVISIONS>
          
      --cacheMaxAge <CACHE_MAX_AGE>
          
      --cacheMaxEntries <CACHE_MAX_ENTRIES>
          
      --cacheMaxSize <CACHE_MAX_SIZE>
          
      --cachePruneInterval <CACHE_PRUNE_INTERVAL>
          [default: 1h]
      --cacheMemoryMax <CACHE_MEMORY_MAX>
          [default: 512MB]
      --s3Bucket <S3_BUCKET>
          
      --s3Prefix <S3_PREFIX>
          [default: ""]
      --s3Region <S3_REGION>
          
      --s3Endpoint <S3_ENDPOINT>
          
      --s3ForcePathStyle
          
      --s3StsEndpoint <S3_STS_ENDPOINT>
          STS endpoint where `AWS_WEB_IDENTITY_TOKEN_FILE` is exchanged for `AWS_ROLE_ARN`'s credentials (`MinIO`, `SeaweedFS`) [env: AWS_ENDPOINT_URL_STS=]
      --gcsBucket <GCS_BUCKET>
          Google Cloud Storage bucket used as the shared cache tier (Application Default Credentials)
      --gcsPrefix <GCS_PREFIX>
          Object-name prefix for cache entries in --gcsBucket [default: ""]
      --nexusUrl <NEXUS_URL>
          Base URL of a Sonatype Nexus Repository instance used as the shared cache tier
      --nexusRepository <NEXUS_REPOSITORY>
          Raw hosted repository on --nexusUrl that holds cache entries
      --nexusPrefix <NEXUS_PREFIX>
          [default: ""]
      --nexusUsername <NEXUS_USERNAME>
          Basic-auth user; the password is read from the `BAZEL_DIFF_NEXUS_PASSWORD` environment variable [env: BAZEL_DIFF_NEXUS_USERNAME=]
      --nexusCaCert <NEXUS_CA_CERT>
          PEM bundle of extra CA certificates to trust for --nexusUrl
  -h, --help
          Print help
  -V, --version
          Print version
```

### `serve-multi` command

```terminal
Run the HTTP impacted-target query service for several repositories at once

Usage: bazel-diff serve-multi [OPTIONS] --repo <NAME=PATH> --cacheDir <CACHE_DIR>

Options:
      --repo <NAME=PATH>
          A repository to serve, as NAME=PATH (repeatable). Queries address one with `repo=NAME`. Every repository shares the hashing flags, the cache and the port
  -v, --verbose
          
  -b, --bazelPath <BAZEL_PATH>
          Path to the Bazel or Bazelisk executable [default: bazel]
  -s, --seed-filepaths <SEED_FILEPATHS>
          File containing workspace-relative paths whose contents seed every target hash
      --bazelStartupOptions <BAZEL_STARTUP_OPTIONS>
          Additional space-separated Bazel startup options
      --bazelCommandOptions <BAZEL_COMMAND_OPTIONS>
          Additional space-separated `bazel query` options
      --cqueryCommandOptions <CQUERY_COMMAND_OPTIONS>
          Additional space-separated `bazel cquery` options
      --fineGrainedHashExternalRepos <FINE_GRAINED_HASH_EXTERNAL_REPOS>
          
      --fineGrainedHashExternalReposFile <FINE_GRAINED_HASH_EXTERNAL_REPOS_FILE>
          
      --labelOnlyModuleExtensions <LABEL_ONLY_MODULE_EXTENSIONS>
          Module extensions (`@rules_rs//rs:extensions.bzl%crate`) whose repositories are used only through labels, never by resolving a toolchain from one of them. The module that owns such an extension then does not stand in for its repositories, so a lockfile bump impacts only the targets that depend on the bumped repository
      --isolatedDependencyRoot <ISOLATED_DEPENDENCY_ROOT>
          Assert that consumers outside this root-isolated usage reach it through ordinary target inputs or BUILD loads. The named root import must cover every generated repository. Keep the whole usage on each such consumer
      --followAliasesOutOfFineGrainedRepos[=<FOLLOW_ALIASES_OUT_OF_FINE_GRAINED_REPOS>]
          Follow aliases in fine-grained repositories into repositories that are not fine-grained, loading the destinations and their dependencies so an edit there impacts the aliases' consumers. Set to false when the destinations are many large repositories whose definitions pin their content, such as the wheel repositories behind `rules_python` pip hubs: they are then hashed through their repository definitions and never fetched [default: true] [possible values: true, false]
      --useModShowToolchains[=<USE_MOD_SHOW_TOOLCHAINS>]
          Discover registered toolchains with `bazel mod show_toolchains` during fine-grained external hashing. Disabling this can miss changes to toolchain inputs or registration order [default: true] [possible values: true, false]
      --useCquery[=<USE_CQUERY>]
          [default: false] [possible values: true, false]
      --cqueryRootExpression <CQUERY_ROOT_EXPRESSION>
          Hash and report the configured top-level targets in this expression
      --cqueryRootExpressionFile <CQUERY_ROOT_EXPRESSION_FILE>
          Read the configured root expression from this file
      --cqueryExpression <CQUERY_EXPRESSION>
          
  -k, --keep_going[=<KEEP_GOING>]
          [default: false] [possible values: true, false]
      --ignoredRuleHashingAttributes <IGNORED_RULE_HASHING_ATTRIBUTES>
          
      --excludeExternalTargets[=<EXCLUDE_EXTERNAL_TARGETS>]
          [default: false] [possible values: true, false]
      --excludeTargetsQuery <EXCLUDE_TARGETS_QUERY>
          
      --alwaysAffectedTags <ALWAYS_AFFECTED_TAGS>
          
      --gitPath <GIT_PATH>
          [default: git]
      --cleanWorkspace
          Remove untracked and ignored files before checkout; configured seeds are preserved
      --cleanWorkspaceExclude <CLEAN_WORKSPACE_EXCLUDE>
          Exact workspace-relative files to preserve during cleanup, separated by commas
      --port <PORT>
          [default: 8080]
      --requestTimeout <REQUEST_TIMEOUT>
          [default: 0]
      --computeSlotDemandAvgWindow <COMPUTE_SLOT_DEMAND_AVG_WINDOW>
          Enable Prometheus workspace demand tracking with this rolling window (e.g. 5s)
      --cacheDir <CACHE_DIR>
          
      --trackDeps[=<TRACK_DEPS>]
          [default: false] [possible values: true, false]
      --dependencyFingerprint[=<DEPENDENCY_FINGERPRINT>]
          Opt-in: only serve cached entries whose external-dependency fingerprint still matches [default: false] [possible values: true, false]
      --partialGraph[=<PARTIAL_GRAPH>]
          Opt-in: derive a revision's hashes from the cached `from` entry without a `bazel query` when the diff between them only edits regular source files; every entry then also records the hashing recipes that makes possible. Incompatible with --useCquery and --alwaysAffectedTags [default: false] [possible values: true, false]
      --partialGraphRebuildPattern <PARTIAL_GRAPH_REBUILD_PATTERNS>
          Glob (`*` within a path segment, `**` across, a pattern without `/` matches the file name) of workspace paths whose change always forces a full generation under --partialGraph
      --allowUntrackedPackages[=<ALLOW_UNTRACKED_PACKAGES>]
          Allow all untracked packages, or only the comma-separated package labels provided
      --no-initial-fetch
          
      --warmupRevision <WARMUP_REVISIONS>
          
      --cacheMaxAge <CACHE_MAX_AGE>
          
      --cacheMaxEntries <CACHE_MAX_ENTRIES>
          
      --cacheMaxSize <CACHE_MAX_SIZE>
          
      --cachePruneInterval <CACHE_PRUNE_INTERVAL>
          [default: 1h]
      --cacheMemoryMax <CACHE_MEMORY_MAX>
          [default: 512MB]
      --s3Bucket <S3_BUCKET>
          
      --s3Prefix <S3_PREFIX>
          [default: ""]
      --s3Region <S3_REGION>
          
      --s3Endpoint <S3_ENDPOINT>
          
      --s3ForcePathStyle
          
      --s3StsEndpoint <S3_STS_ENDPOINT>
          STS endpoint where `AWS_WEB_IDENTITY_TOKEN_FILE` is exchanged for `AWS_ROLE_ARN`'s credentials (`MinIO`, `SeaweedFS`) [env: AWS_ENDPOINT_URL_STS=]
      --gcsBucket <GCS_BUCKET>
          Google Cloud Storage bucket used as the shared cache tier (Application Default Credentials)
      --gcsPrefix <GCS_PREFIX>
          Object-name prefix for cache entries in --gcsBucket [default: ""]
      --nexusUrl <NEXUS_URL>
          Base URL of a Sonatype Nexus Repository instance used as the shared cache tier
      --nexusRepository <NEXUS_REPOSITORY>
          Raw hosted repository on --nexusUrl that holds cache entries
      --nexusPrefix <NEXUS_PREFIX>
          [default: ""]
      --nexusUsername <NEXUS_USERNAME>
          Basic-auth user; the password is read from the `BAZEL_DIFF_NEXUS_PASSWORD` environment variable [env: BAZEL_DIFF_NEXUS_USERNAME=]
      --nexusCaCert <NEXUS_CA_CERT>
          PEM bundle of extra CA certificates to trust for --nexusUrl
  -h, --help
          Print help
  -V, --version
          Print version
```
<!-- END_SECTION: cli-help -->

### What does the SHA256 value of `generate-hashes` represent?

`generate-hashes` is a canonical SHA256 value representing all attributes and inputs into a target. These inputs
are the summation of the rule implementation hash, the SHA256 value
for every attribute of the rule and then the summation of the SHA256 value for
all `rule_inputs` using the same exact algorithm. For source_file inputs the
content of the file are converted into a SHA256 value.

A few inputs are normalized or extended on the way in:

* A source label that names a **directory** hashes the whole tree (entry names, kinds, file
  contents and executable bits, symlink targets), so an edit inside it impacts its consumers.
* With fine-grained external hashing, ordinary queries can use `bazel mod show_toolchains`
  (Bazel 9.4+) to discover registered toolchains. Loading their implementations can fetch
  large repositories for platforms you never build for. Set `--useModShowToolchains=false`
  (or `--no-useModShowToolchains`) at both revisions to keep fine-grained hashing and use
  the same fallback as Bazel versions without this command. This can miss changes to
  registration order or files used only by a registered toolchain, such as a workspace
  script referenced by an external toolchain implementation.
* Outside `--isolatedDependencyRoot`, ordinary query checks native aliases in repositories named
  by `--fineGrainedHashExternalRepos` or `--fineGrainedHashExternalReposFile` when returned inputs
  reach them. On Bazel 8 and later, a metadata query identifies missing `actual` targets and a
  dependency query adds their dependencies and build files. A literal binding on a reached fine
  alias is followed through literal ordinary aliases already returned by the primary query until
  the first missing destination.
  A configurable ordinary alias already in the primary query contributes missing branches only
  through the package inventory below. Each reached native alias hashes its evaluated `actual`
  binding, including the destination for each `select()` condition. Acquired library rules also
  hash the BUILD and Starlark files that define them.
  When that dependency query returns rules from external packages, the same input walk also checks
  reached ordinary aliases for missing `actual` targets in those packages. One query inventories
  the matching packages; only the named targets and their dependencies returned by that inventory
  enter the graph. Newly acquired aliases use the same binding hash, and inputs absent from the
  inventory retain the existing repository fallback.
  Earlier Bazel versions skip this alias acquisition. Full source hashing with these repository
  options reads every returned regular external source file from Bazel's output base, including
  files in the primary query. The same read applies when no alias query runs. Partial generation
  records these digests for offline reuse. Source overrides use repository inputs for files
  outside the named repositories. Outside partial generation, a content map (as `serve` uses)
  leaves the other external source files unread: each hashes to the same constant and gets no
  entry of its own, though its consumers still hash it. A repository with no other entry keeps
  one such file, so module changes still find it.
  A supplemental query failure stops strict generation. With `--keep_going`, generation reports
  the failure and uses the primary target graph.
* A **repository rule** (`//external:*`) that pins its download with `sha256` or `integrity` is
  hashed without its `url`/`urls`, since a mirror or registry move cannot change what it fetches.
  The main-repository files its attributes name -- patches, build files, lock files -- are hashed
  by content, so a changed patch is a changed repository.
  A main-repository *target* its attributes name is a dependency of the repository's node: a
  repository rule can write that label into a BUILD file of its own, as `rules_go`'s
  `go_sdk.nogo(nogo = "//...")` does for `@io_bazel_rules_nogo`, whose alias every Go rule
  depends on through `_nogo`. A repository whose repository mapping holds such a node, directly
  or through other such repositories, depends on it too, so a change to the target reaches the
  Go rules of every module that maps `rules_go`. Only labels that are main-graph nodes count
  (package patterns such as `//pkg:__subpackages__` do not), and other mapping entries add no
  edge. A label a repository rule writes without receiving it as a whole attribute value is not
  seen. Under `--useCquery`, these synthetic repository edges are not added: the default
  `deps(//...:all-targets)` query already returns resolved dependencies through external targets.
  An attribute that names a workspace path absolutely (a crate or Go module built from a directory
  in the workspace, a `file://%workspace%` registry URL) is hashed relative to the workspace, so
  identical checkouts at different paths hash the same.
  In query mode the module that owns a module extension stands in for every repository the
  extension generates, because a toolchain resolved from one of them is not a query input. Every
  target that uses a rule of the owning module, every target of a module with a `bazel_dep` path
  to it, and every fine-grained target inside one of those repositories therefore changes whenever
  any repository of the extension does: a `go.mod` bump through gazelle's `go_deps` or a
  `pnpm-lock.yaml` bump through rules_js's `npm` impacts most of the workspace. Listing the
  extension in `--labelOnlyModuleExtensions` (for example
  `@gazelle//:extensions.bzl%go_deps` or `@rules_rs//rs:extensions.bzl%crate`) asserts that its
  repositories are used only through labels, which the query reports, so the owning module no
  longer stands in for them. Do not list an extension that generates a toolchain, such as
  `rules_go`'s `go_sdk`: a change to it would be missed. An extension whose name another `.bzl` file of the same
  module also exports is reported and ignored, since Bazel tells their repositories apart only by
  a numeric suffix.
  `--isolatedDependencyRoot=@crates` asserts that every outside consumer of this
  root-isolated usage reaches a member through a target input or a BUILD load in the ordinary
  query. Do not enable it for usages that supply an implicitly selected toolchain, or whose
  contents an outside repository rule copies through an unrepresented path. Inside the usage,
  repository reads must be covered by the queried inputs or typed label paths. A generator
  that constructs another filename relative to a label is not covered by that label alone.
  The named effective root import must be the only imported member. The query includes its
  dependency closure and build files. Each observed outside consumer retains the whole usage, including hidden siblings.
  Other usages keep their existing owner dependencies. Generation requires ordinary query with
  supported Bzlmod discovery and fails on an unrecognized mapping, an incomplete inventory, or a
  known outside repository-file reader.
  Typed labels hash their contents, mode, and absence at their filesystem location, regardless
  of target kind. A reader that relies on the location of a symlink rather than its contents
  does not satisfy this contract.
  Unavailable repositories, unreadable inputs, or unsupported directory entries fail generation.
  Use `generate_hashes` when using this mode through the library. The raw target API cannot retain
  the repository inputs, and `serve` does not support this mode. Review the assertion
  if the root import is rebound.
  Bzlmod repositories are read from `bazel mod show_repo`, asked for by name in as many
  invocations as the platform's command-line limit allows, or in one `--all_repos` invocation
  when that would take several. The limit is 8191 characters wherever `cmd.exe` is involved --
  a `--bazelPath` naming a batch file, or Bazelisk running a workspace's `tools/bazel.bat`
  wrapper -- so on Windows each invocation is given at most 6 KiB of names. Set
  `BAZEL_DIFF_MOD_ARGUMENT_BYTE_BUDGET` to a byte count to change that on any platform.
* A rule's **Starlark instantiation stack** hashes the `.bzl` and `.scl` files that instantiated it.
  Absolute workspace paths are normalized to workspace-relative names. During full physical source
  hashing, a returned and resolved external Starlark source is matched by its path and hashed under
  its repository label. This preserves macro changes when a `select()` keeps the same input labels
  but changes their branches. Unknown paths outside the workspace remain ignored.
* A **dependency cycle** in the query graph (which a build never sees, but which rules_go's
  `go_context_data` and nogo analyzers form through non-dependency attributes) no longer fails
  hashing. The back edge is hashed from the entered target's own definition, with a one-line
  warning naming the cycle. Targets are visited in label order so the result does not depend on
  the order `bazel query` emitted them.

## Installing

### Prebuilt binaries (recommended)

Every [release](https://github.com/Tinder/bazel-diff/releases) includes platform binaries.
Linux binaries are statically linked with musl:

```terminal
# Linux amd64
curl -Lo bazel-diff https://github.com/Tinder/bazel-diff/releases/latest/download/bazel-diff-rust-linux-amd64
chmod +x bazel-diff

# Linux arm64
curl -Lo bazel-diff https://github.com/Tinder/bazel-diff/releases/latest/download/bazel-diff-rust-linux-arm64
chmod +x bazel-diff

# macOS arm64
curl -Lo bazel-diff https://github.com/Tinder/bazel-diff/releases/latest/download/bazel-diff-rust-macos-arm64
chmod +x bazel-diff
```

Windows amd64: download `bazel-diff-rust-windows-amd64.exe` from the
[latest release](https://github.com/Tinder/bazel-diff/releases/latest).

### Integrate into your project

With Bazel 8 or higher, add the following to your `MODULE.bazel`:

```bazel
bazel_dep(name = "bazel-diff", version = "88.0.0")
```

You can now run the tool with:

```terminal
bazel run @bazel-diff//:bazel-diff -- --help
```

On Windows, add `--host_platform=@bazel-diff//platforms:windows_msvc` and
`--legacy_external_runfiles` before `--`. Windows builds need Visual Studio with the
C++ build tools installed.
Bazel does not read a dependency's `.bazelrc`.

Bzlmod is required; `@bazel-diff//:bazel-diff-rust` is an alias for the same binary.

### Build from Source

Use Bazel 8 or higher. Bazel downloads the Rust and C/C++ toolchains:

```terminal
bazel run :bazel-diff -- --help
```

Release binaries are written to `bazel-bin/release/bazel-diff-rust-<os>-<arch>[.exe]`:

```terminal
make release_rust_binary              # bazel build //release:bazel-diff-rust --config=release
make release_rust_binary_linux        # ... --config=release-linux
make release_rust_binary_linux_arm64  # ... --config=release-linux-arm64
```

`--config=release-linux` and `--config=release-linux-arm64` build static musl
binaries for amd64 and arm64, respectively. Both support cross-compilation from
Linux and Apple Silicon macOS.

#### Debugging (when running from source)

To run `bazel-diff` with debug logging, run your commands with the `verbose` config like so:

```terminal
bazel run :bazel-diff --config=verbose -- --help
```

## Contributors

<!-- BEGIN_SECTION: contributors -->
<table>
  <tr>
    <td align="center"><a href="https://github.com/tinder-maxwellelliott"><img src="https://avatars.githubusercontent.com/u/56700854?s=64" width="64" alt="Maxwell Elliott"/><br/><sub><b>Maxwell Elliott</b></sub></a></td>
    <td align="center"><a href="https://github.com/tamird"><img src="https://avatars.githubusercontent.com/u/1535036?s=64" width="64" alt="Tamir Duberstein"/><br/><sub><b>Tamir Duberstein</b></sub></a></td>
    <td align="center"><a href="https://github.com/honnix"><img src="https://avatars.githubusercontent.com/u/158892?s=64" width="64" alt="Honnix"/><br/><sub><b>Honnix</b></sub></a></td>
    <td align="center"><a href="https://github.com/fa93hws"><img src="https://avatars.githubusercontent.com/u/10626756?s=64" width="64" alt="eric wang"/><br/><sub><b>eric wang</b></sub></a></td>
    <td align="center"><a href="https://github.com/Spikhalskiy"><img src="https://avatars.githubusercontent.com/u/532108?s=64" width="64" alt="Dmitry Spikhalsky"/><br/><sub><b>Dmitry Spikhalsky</b></sub></a></td>
    <td align="center"><a href="https://github.com/fa93hws"><img src="https://avatars.githubusercontent.com/u/10626756?s=64" width="64" alt="Eric Wang"/><br/><sub><b>Eric Wang</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/tgeng"><img src="https://avatars.githubusercontent.com/u/29584386?s=64" width="64" alt="Tianyu Geng"/><br/><sub><b>Tianyu Geng</b></sub></a></td>
    <td align="center"><a href="https://github.com/BalestraPatrick"><img src="https://avatars.githubusercontent.com/u/3658887?s=64" width="64" alt="Patrick Balestra"/><br/><sub><b>Patrick Balestra</b></sub></a></td>
    <td align="center"><a href="https://github.com/purkhusid"><img src="https://avatars.githubusercontent.com/u/5622403?s=64" width="64" alt="Daniel P. Purkhus"/><br/><sub><b>Daniel P. Purkhus</b></sub></a></td>
    <td align="center"><a href="https://github.com/alexeagle"><img src="https://avatars.githubusercontent.com/u/47395?s=64" width="64" alt="Alex Eagle"/><br/><sub><b>Alex Eagle</b></sub></a></td>
    <td align="center"><a href="https://github.com/Malinskiy"><img src="https://avatars.githubusercontent.com/u/2089114?s=64" width="64" alt="Anton Malinskiy"/><br/><sub><b>Anton Malinskiy</b></sub></a></td>
    <td align="center"><a href="https://github.com/alexnovak"><img src="https://avatars.githubusercontent.com/u/7763722?s=64" width="64" alt="Alex Novak"/><br/><sub><b>Alex Novak</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/lukasmi93"><img src="https://avatars.githubusercontent.com/u/194943870?s=64" width="64" alt="lukasmi93"/><br/><sub><b>lukasmi93</b></sub></a></td>
    <td align="center"><a href="https://github.com/rdark"><img src="https://avatars.githubusercontent.com/u/260691?s=64" width="64" alt="rdark"/><br/><sub><b>rdark</b></sub></a></td>
    <td align="center"><a href="https://github.com/sy-be"><img src="https://avatars.githubusercontent.com/u/13901671?s=64" width="64" alt="Sy Babayev"/><br/><sub><b>Sy Babayev</b></sub></a></td>
    <td align="center"><a href="https://github.com/chuxiongshen"><img src="https://avatars.githubusercontent.com/u/188926692?s=64" width="64" alt="Chuxiong Shen"/><br/><sub><b>Chuxiong Shen</b></sub></a></td>
    <td align="center"><a href="https://github.com/csmoe"><img src="https://avatars.githubusercontent.com/u/35686186?s=64" width="64" alt="csmoe"/><br/><sub><b>csmoe</b></sub></a></td>
    <td align="center"><a href="https://github.com/BarrettStephen"><img src="https://avatars.githubusercontent.com/u/9559818?s=64" width="64" alt="Stephen Barrett"/><br/><sub><b>Stephen Barrett</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/ViggedalZenseact"><img src="https://avatars.githubusercontent.com/u/174004696?s=64" width="64" alt="ViggedalZenseact"/><br/><sub><b>ViggedalZenseact</b></sub></a></td>
    <td align="center"><a href="https://github.com/corypaik"><img src="https://avatars.githubusercontent.com/u/36490981?s=64" width="64" alt="Cory Paik"/><br/><sub><b>Cory Paik</b></sub></a></td>
    <td align="center"><sub><b>Ted Kaplan</b></sub></td>
    <td align="center"><a href="https://github.com/sharmila-oai"><img src="https://avatars.githubusercontent.com/u/257629015?s=64" width="64" alt="Sharmila"/><br/><sub><b>Sharmila</b></sub></a></td>
    <td align="center"><a href="https://github.com/dkostyrev"><img src="https://avatars.githubusercontent.com/u/183590?s=64" width="64" alt="Dmitrii Kostyrev"/><br/><sub><b>Dmitrii Kostyrev</b></sub></a></td>
    <td align="center"><a href="https://github.com/jmthvt"><img src="https://avatars.githubusercontent.com/u/1737199?s=64" width="64" alt="Jérémy Mathevet"/><br/><sub><b>Jérémy Mathevet</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/nikhilbirmiwal"><img src="https://avatars.githubusercontent.com/u/65141192?s=64" width="64" alt="Nikhil Birmiwal"/><br/><sub><b>Nikhil Birmiwal</b></sub></a></td>
    <td align="center"><a href="https://github.com/morozov"><img src="https://avatars.githubusercontent.com/u/59683?s=64" width="64" alt="Sergei Morozov"/><br/><sub><b>Sergei Morozov</b></sub></a></td>
    <td align="center"><a href="https://github.com/fahhem"><img src="https://avatars.githubusercontent.com/u/306100?s=64" width="64" alt="Fahrzin Hemmati"/><br/><sub><b>Fahrzin Hemmati</b></sub></a></td>
    <td align="center"><a href="https://github.com/JaimeLennox"><img src="https://avatars.githubusercontent.com/u/1424638?s=64" width="64" alt="Jaime Lennox"/><br/><sub><b>Jaime Lennox</b></sub></a></td>
    <td align="center"><a href="https://github.com/meltsufin-oscar"><img src="https://avatars.githubusercontent.com/u/342711399?s=64" width="64" alt="meltsufin-oscar"/><br/><sub><b>meltsufin-oscar</b></sub></a></td>
    <td align="center"><a href="https://github.com/CaerusKaru"><img src="https://avatars.githubusercontent.com/u/416563?s=64" width="64" alt="CaerusKaru"/><br/><sub><b>CaerusKaru</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/rdelfin"><img src="https://avatars.githubusercontent.com/u/3235566?s=64" width="64" alt="Ricardo Delfin"/><br/><sub><b>Ricardo Delfin</b></sub></a></td>
    <td align="center"><a href="https://github.com/bala-evani-ai"><img src="https://avatars.githubusercontent.com/u/241827517?s=64" width="64" alt="Balasubramanyam Evani"/><br/><sub><b>Balasubramanyam Evani</b></sub></a></td>
    <td align="center"><a href="https://github.com/ekohlwey"><img src="https://avatars.githubusercontent.com/u/472537?s=64" width="64" alt="Ed Kohlwey"/><br/><sub><b>Ed Kohlwey</b></sub></a></td>
    <td align="center"><a href="https://github.com/ahewitson-ops"><img src="https://avatars.githubusercontent.com/u/285948060?s=64" width="64" alt="Andrew Hewitson"/><br/><sub><b>Andrew Hewitson</b></sub></a></td>
    <td align="center"><a href="https://github.com/dzbarsky"><img src="https://avatars.githubusercontent.com/u/1565842?s=64" width="64" alt="David Zbarsky"/><br/><sub><b>David Zbarsky</b></sub></a></td>
    <td align="center"><a href="https://github.com/q4rk"><img src="https://avatars.githubusercontent.com/u/214901060?s=64" width="64" alt="Eje Daniel"/><br/><sub><b>Eje Daniel</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/tinder-cwybranowski"><img src="https://avatars.githubusercontent.com/u/40372184?s=64" width="64" alt="Connor Wybranowski"/><br/><sub><b>Connor Wybranowski</b></sub></a></td>
    <td align="center"><a href="https://github.com/ihasdapie"><img src="https://avatars.githubusercontent.com/u/54821716?s=64" width="64" alt="Brian"/><br/><sub><b>Brian</b></sub></a></td>
    <td align="center"><a href="https://github.com/hazel-sudzilouski-ai"><img src="https://avatars.githubusercontent.com/u/291898786?s=64" width="64" alt="hazel-sudzilouski-ai"/><br/><sub><b>hazel-sudzilouski-ai</b></sub></a></td>
    <td align="center"><a href="https://github.com/SimonFoobar648"><img src="https://avatars.githubusercontent.com/u/245426116?s=64" width="64" alt="SimonFoobar648"/><br/><sub><b>SimonFoobar648</b></sub></a></td>
    <td align="center"><a href="https://github.com/dgollahon-plaid"><img src="https://avatars.githubusercontent.com/u/179647366?s=64" width="64" alt="dgollahon-plaid"/><br/><sub><b>dgollahon-plaid</b></sub></a></td>
    <td align="center"><a href="https://github.com/jmwachtel"><img src="https://avatars.githubusercontent.com/u/1046228?s=64" width="64" alt="jmwachtel"/><br/><sub><b>jmwachtel</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/Ahajha"><img src="https://avatars.githubusercontent.com/u/44127594?s=64" width="64" alt="Alex Trotta"/><br/><sub><b>Alex Trotta</b></sub></a></td>
    <td align="center"><a href="https://github.com/nollbit"><img src="https://avatars.githubusercontent.com/u/99957?s=64" width="64" alt="Johan Mjönes"/><br/><sub><b>Johan Mjönes</b></sub></a></td>
    <td align="center"><a href="https://github.com/lucasteixeira-cb"><img src="https://avatars.githubusercontent.com/u/116316841?s=64" width="64" alt="Lucas Teixeira"/><br/><sub><b>Lucas Teixeira</b></sub></a></td>
    <td align="center"><a href="https://github.com/GuillaumeVW"><img src="https://avatars.githubusercontent.com/u/53425033?s=64" width="64" alt="Guillaume Van Wassenhove"/><br/><sub><b>Guillaume Van Wassenhove</b></sub></a></td>
    <td align="center"><a href="https://github.com/fmeum"><img src="https://avatars.githubusercontent.com/u/4312191?s=64" width="64" alt="Fabian Meumertzheim"/><br/><sub><b>Fabian Meumertzheim</b></sub></a></td>
    <td align="center"><a href="https://github.com/blockjon-dd"><img src="https://avatars.githubusercontent.com/u/117850895?s=64" width="64" alt="Jonathan Block"/><br/><sub><b>Jonathan Block</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/alex-torok"><img src="https://avatars.githubusercontent.com/u/8749956?s=64" width="64" alt="Alex Torok"/><br/><sub><b>Alex Torok</b></sub></a></td>
    <td align="center"><a href="https://github.com/naveenOnarayanan"><img src="https://avatars.githubusercontent.com/u/3528131?s=64" width="64" alt="Naveen Narayanan"/><br/><sub><b>Naveen Narayanan</b></sub></a></td>
    <td align="center"><a href="https://github.com/OniOni"><img src="https://avatars.githubusercontent.com/u/385657?s=64" width="64" alt="Mathieu Sabourin"/><br/><sub><b>Mathieu Sabourin</b></sub></a></td>
    <td align="center"><a href="https://github.com/andre-alves"><img src="https://avatars.githubusercontent.com/u/7773955?s=64" width="64" alt="André"/><br/><sub><b>André</b></sub></a></td>
    <td align="center"><a href="https://github.com/bz-canva"><img src="https://avatars.githubusercontent.com/u/125319243?s=64" width="64" alt="Boris"/><br/><sub><b>Boris</b></sub></a></td>
    <td align="center"><a href="https://github.com/chenrui333"><img src="https://avatars.githubusercontent.com/u/1580956?s=64" width="64" alt="Rui Chen"/><br/><sub><b>Rui Chen</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/sanju-naik"><img src="https://avatars.githubusercontent.com/u/66404008?s=64" width="64" alt="Sanju Naik"/><br/><sub><b>Sanju Naik</b></sub></a></td>
    <td align="center"><a href="https://github.com/lalten"><img src="https://avatars.githubusercontent.com/u/11611719?s=64" width="64" alt="Laurenz"/><br/><sub><b>Laurenz</b></sub></a></td>
    <td align="center"><a href="https://github.com/molar"><img src="https://avatars.githubusercontent.com/u/1433210?s=64" width="64" alt="mla"/><br/><sub><b>mla</b></sub></a></td>
    <td align="center"><a href="https://github.com/tinder-yukisawa"><img src="https://avatars.githubusercontent.com/u/54122444?s=64" width="64" alt="tinder-yukisawa"/><br/><sub><b>tinder-yukisawa</b></sub></a></td>
    <td align="center"><a href="https://github.com/KevinJiao"><img src="https://avatars.githubusercontent.com/u/9851473?s=64" width="64" alt="Kevin Jiao"/><br/><sub><b>Kevin Jiao</b></sub></a></td>
    <td align="center"><a href="https://github.com/vcase"><img src="https://avatars.githubusercontent.com/u/10698795?s=64" width="64" alt="Vincent Case"/><br/><sub><b>Vincent Case</b></sub></a></td>
  </tr>
  <tr>
    <td align="center"><a href="https://github.com/fh-wpanfil"><img src="https://avatars.githubusercontent.com/u/262680997?s=64" width="64" alt="Walt Panfil"/><br/><sub><b>Walt Panfil</b></sub></a></td>
    <td align="center"><a href="https://github.com/mehran-prs"><img src="https://avatars.githubusercontent.com/u/22454054?s=64" width="64" alt="Mehran Poursadeghi"/><br/><sub><b>Mehran Poursadeghi</b></sub></a></td>
  </tr>
</table>
<!-- END_SECTION: contributors -->

## Learn More

Take a look at the following bazelcon talks to learn more about `bazel-diff`:

* [BazelCon 2023: Improving CI efficiency with Bazel querying and bazel-diff](https://www.youtube.com/watch?v=QYAbmE_1fSo)
* [BazelCon 2024: Not Going the Distance: Filtering Tests by Build Graph Distance](https://youtu.be/Or0o0Q7Zc1w?si=nIIkTH6TP-pcPoRx)
* [BazelCon 2025:
Precision CI at Scale: Target-Aware Workflows with Bazel Diff - Maxwell Elliott & Connor Wybranowski](https://youtu.be/rCFc3tFcVVE?si=WF8HdCyOBQEAHGL4)

## Star History

<a href="https://star-history.dera.page/#Tinder/bazel-diff&type=Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://star-history.dera.page/svg?repos=Tinder/bazel-diff&type=Date&theme=dark" />
    <source media="(prefers-color-scheme: light)" srcset="https://star-history.dera.page/svg?repos=Tinder/bazel-diff&type=Date" />
    <img alt="Star History Chart" src="https://star-history.dera.page/svg?repos=Tinder/bazel-diff&type=Date" />
  </picture>
</a>

## Running the tests

The unit tests, lint gates and tooling tests:

```terminal
bazel test //:rust_tests //:rust_clippy_check //:rust_format_check //tools/...
```

The end-to-end suite drives the real binary against fixture workspaces with a nested Bazel,
one target per case (see [`tools/e2e/README.md`](tools/e2e/README.md)):

```terminal
bazel test //tests:e2e_test
```

## Proving a performance change

A change that claims to make bazel-diff faster or leaner proves it with the perf-proof
harness, and only with it: it is the one piece of evidence a performance PR carries. The
harness builds a bazel-diff binary from each side of your changeset, runs both on Bazel
workspaces of several sizes (interleaved, so drift lands on both sides), measures what the
bazel-diff process itself cost in CPU time and peak memory, checks that both sides produced
byte-identical hashes and the same impacted set, and renders a verdict with a significance
test behind it:

```terminal
make perf-proof
```

That compares `HEAD` with its merge-base on `master`. Other changesets:

```terminal
python3 tools/perf/perf_proof.py --base v70.0.0 --candidate my-branch
python3 tools/perf/perf_proof.py --base master --patch 0001-faster.patch
python3 tools/perf/perf_proof.py --candidate WORKTREE   # the uncommitted working tree
```

Attach the resulting `perf-proof-summary.md` to the PR. See
[`tools/perf/README.md`](tools/perf/README.md) for the stages, the metrics, how the verdict is
decided, and the flags (workload sizes, iterations, a real repository, prebuilt binaries).

## Code coverage

CI enforces a minimum **90% line coverage** on production sources. Rust
(`src/...`, `tools/coverage/src/...`) and Go (`tools/go/...`) are gated
**independently** at 90% each, so thin coverage in one language can't hide
behind well-covered code in another. To run the same checks locally:

```terminal
make coverage
```

This invokes
`bazel coverage --combined_report=lcov //src:cli_tests //src:rust_tests //tools:coverage_check_test //tools/coverage/... //tools/go/...`
and then runs `//tools:coverage-check` twice against the resulting LCOV report — once for
the Rust sources and once scoped to `tools/go/` (`--include tools/go/`). The check is
a Python `py_binary` ([`tools/coverage_check.py`](tools/coverage_check.py)) that prints a
per-file table sorted by coverage (worst first), the overall percentage, and exits
non-zero if the scoped coverage is below the threshold.

If you've already produced a coverage report and just want to re-check the threshold,
`make coverage-check` runs only the binary against `bazel-out/_coverage/_coverage_report.dat`.

The enforcement logic itself is tested under `//tools:coverage_check_test` — run it
directly with `make coverage-test` (or `bazel test //tools:coverage_check_test`).

### Per-target coverage minimums

In addition to the repo-wide gate above, individual test targets declare their own
line-coverage minimums, enforced *during* the coverage run itself by a Rust LCOV
merger ([`tools/coverage/`](tools/coverage/)) that replaces Bazel's built-in one
(`coverage --coverage_output_generator=//tools/coverage:lcov_merger` in `.bazelrc`).
Bazel only invokes the merger for `bazel coverage`, so plain `bazel test` runs are
unaffected. A target opts in through its `env` attribute via
`//tools/coverage:defs.bzl`:

```starlark
load("//tools/coverage:defs.bzl", "coverage_enforced_test")

coverage_enforced_test(
    rule = go_test,          # any test rule with the standard `env` attribute
    name = "sample_test",
    coverage_include = ["tools/go/"],
    ...
)
```

The default minimum is 90%. Go (`//tools/go/sample:sample_test`), the Rust
LCOV merger (`//tools/coverage:lcov_merger_test`) and the CLI itself
(`//src:cli_tests` and `//src:rust_tests`) all carry minimums. When a
target's merged report falls below its minimum, the coverage run fails that
target and the test log contains a per-file breakdown. See
[`tools/coverage/README.md`](tools/coverage/README.md) for details.

For an interactive HTML report (annotated source with covered/uncovered lines
highlighted), use `make coverage-html`. This requires the `lcov` package
(`brew install lcov` on macOS, `apt-get install lcov` on Debian/Ubuntu) and writes
the report to `coverage-html/index.html`. The threshold gate still runs and still
sets the exit code — HTML is an additional artifact, not a replacement.

To experiment with a different threshold (e.g. while ratcheting up), set
`COVERAGE_THRESHOLD`:

```terminal
COVERAGE_THRESHOLD=80 make coverage
```

The CI matrix runs the same check on every Linux/macOS test job, so a PR cannot
land if it drops main-source line coverage below the threshold.

## Versioning

We use [SemVer](http://semver.org/) for versioning. For the versions available,
see the [tags on this repository](https://github.com/Tinder/bazel-diff/tags).

## License

---

```text
Copyright (c) 2020, Match Group, LLC
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:
    * Redistributions of source code must retain the above copyright
      notice, this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above copyright
      notice, this list of conditions and the following disclaimer in the
      documentation and/or other materials provided with the distribution.
    * Neither the name of Match Group, LLC nor the names of its contributors
      may be used to endorse or promote products derived from this software
      without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL MATCH GROUP, LLC BE LIABLE FOR ANY
DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
(INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND
ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```
