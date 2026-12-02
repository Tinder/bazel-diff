#!/bin/sh
# Container entry for the serve-stress-alpine crons:
#   .github/workflows/serve-stress-alpine.yml       (hermetic fabricated workspace)
#   .github/workflows/serve-stress-alpine-real.yml  (real repos via REAL_* env)
#
# Runs tools/serve_stress.py inside an x86_64 Alpine (musl) container hard-capped at 8 GiB /
# few vCPUs, to surface performance choke points on a low-resource node: serve's own memory
# footprint, `bazel query` server cost, git checkout latency, and OOM behavior that a
# 4-core/16 GiB glibc runner never shows. Hermetic and real-repo modes share this entry so the
# musl / cgroup footprint path is identical; only the harness args differ.
#
# The host workflow stages everything this script needs into one directory (mounted here,
# path-independent -- the script locates it from $0):
#
#   <stage>/bazel-diff                the statically linked musl binary (//release:bazel-diff-rust
#                                     --config=release-linux) built on the glibc host
#   <stage>/bazel-glibc               the official bazel release binary (see version note below)
#   <stage>/.bazelversion             copied into fabricated workspaces (harness expects it)
#   <stage>/tools/serve_stress.py     the harness + its shared plumbing + this script
#   <stage>/tools/serve_harness.py
#
# bazel-glibc version: hermetic serve-stress-alpine.yml stages bazel-diff's .bazelversion so
# numbers compare cleanly across hermetic pipelines. serve-stress-alpine-real.yml may instead
# stage the *target repo's* concrete X.Y.Z pin (peeked on the host) when that repo needs a
# newer Bazel to parse its BUILD files; floating/missing pins still fall back to bazel-diff's
# pin. Either way this script just probes and runs whatever binary was staged.
#
# Building bazel-diff *inside* Alpine would require a full Bazel toolchain to work under musl --
# the most fragile possible path -- so the binary is cross-built on the host (it is the same
# static musl asset the release publishes) and only *run* here. The one genuinely glibc-bound
# piece is the `bazel` binary that serve shells out to for `bazel query`: official releases are
# glibc-linked and there is no official musl build. Two flavors are attempted, best first, each proven with a real probe
# query before the 30+ minute harness commits to it:
#
#   1. the official release binary under gcompat (glibc shim), with the server JVM redirected to
#      the musl OpenJDK via a system bazelrc (`startup --server_javabase=...`) -- hermetic runs
#      keep this version identical to the other stress pipelines; real-repo runs may use the
#      target's concrete pin (still under the same gcompat + server_javabase path);
#   2. a musl-native bazel from the Alpine package repos (version may lag; recorded as the
#      "flavor" in the footprint JSON so runs remain interpretable).
#
# Inputs (env):
#   QUICK -- non-empty runs the reduced --quick profile (hermetic only; real-repo ignores it).
#   REAL_REPO_URL / REAL_FROM / REAL_TO / REAL_CLONE_ARGS -- enable real-repo mode (same flags as
#     tools/serve_stress.py). REAL_CLONE_ARGS should be a single token like `--depth=50`.
#   OUT_PREFIX -- basename for metrics/summary/footprint under <stage>
#     (default: serve-stress-alpine; real cron uses serve-stress-alpine-real-<size>).
# Outputs (written to <stage>): ${OUT_PREFIX}-metrics.json, ${OUT_PREFIX}-summary.md (harness),
# plus ${OUT_PREFIX}-footprint.json and a footprint section appended to the summary (cgroup peak
# memory / OOM-kill counts -- the low-resource signal this pipeline exists to capture). Exit
# code is the harness's.
set -eu

STAGE=$(cd "$(dirname "$0")/.." && pwd)
OUT_PREFIX=${OUT_PREFIX:-serve-stress-alpine}
echo "== stage: $STAGE"
echo "== out prefix: $OUT_PREFIX"
cat /etc/alpine-release

# ------------------------------------------------------------------------------------------
# Packages: harness deps (python3, git + git daemon), ca-certificates for HTTPS real-repo
# clones, the musl JDK that runs the (redirected) bazel server, and the glibc shim for the
# official bazel client. bazel-diff itself is static and needs nothing.
# ------------------------------------------------------------------------------------------
apk add --no-cache python3 git git-daemon ca-certificates openjdk21-jdk gcompat libstdc++ libgcc

# ------------------------------------------------------------------------------------------
# gcompat does not export glibc's `__res_init`, which the official glibc `cargo` imports. A
# real repo whose module extensions run host cargo (bazel.git via rules_rs' `crate` extension)
# then fails extension evaluation with "Error relocating .../bin/cargo: __res_init: symbol not
# found", every `bazel mod dump_repo_mapping` for its repositories exits non-zero, and serve
# (correctly) answers 400 "repository mappings needed by targets failed" for every request.
# Forward the symbol to musl's res_init from a tiny shim and make libgcompat itself depend on
# it: musl has no ld.so.preload, and LD_PRELOAD would not survive Bazel's repository-rule
# environment, whereas every glibc binary already loads libgcompat. Best effort -- a failure
# here only matters to repos that need it, and they report it clearly.
# ------------------------------------------------------------------------------------------
install_res_init_shim() {
    gcompat_lib=$(ls /lib/libgcompat.so.* 2>/dev/null | head -1)
    [ -n "$gcompat_lib" ] || { echo "no libgcompat found"; return 1; }
    apk add --no-cache gcc musl-dev patchelf >/dev/null || return 1
    printf '#include <resolv.h>\nint __res_init(void) { return res_init(); }\n' > /tmp/res-init-shim.c
    gcc -shared -fPIC -O2 -o /lib/libgcompat-res-init-shim.so /tmp/res-init-shim.c || return 1
    patchelf --add-needed libgcompat-res-init-shim.so "$gcompat_lib" || return 1
    echo "== gcompat: __res_init shim installed ($gcompat_lib)"
}
install_res_init_shim || echo "WARN: could not install the gcompat __res_init shim; glibc cargo will not run" >&2

JAVA_HOME=/usr/lib/jvm/default-jvm
if [ ! -x "$JAVA_HOME/bin/java" ]; then
    JAVA_HOME=$(ls -d /usr/lib/jvm/java-21-openjdk* 2>/dev/null | head -1)
fi
[ -n "$JAVA_HOME" ] && [ -x "$JAVA_HOME/bin/java" ] || {
    echo "ERROR: no usable JDK under /usr/lib/jvm" >&2; exit 2; }
export JAVA_HOME
export PATH="$JAVA_HOME/bin:$PATH"
java -version 2>&1 | head -2

# ------------------------------------------------------------------------------------------
# The launcher the harness invokes (base.LAUNCHER = <stage>/bazel-bin/src/bazel-diff, since
# REPO_ROOT is derived from serve_stress.py's location). The staged binary is static, so it
# is placed there as-is; --skip-build makes the harness use it.
# ------------------------------------------------------------------------------------------
mkdir -p "$STAGE/bazel-bin/src"
cp "$STAGE/bazel-diff" "$STAGE/bazel-bin/src/bazel-diff"
chmod +x "$STAGE/bazel-bin/src/bazel-diff"
"$STAGE/bazel-bin/src/bazel-diff" --version

# ------------------------------------------------------------------------------------------
# Pick a bazel that actually works on this musl userland (see flavor list in the header).
# ------------------------------------------------------------------------------------------

# A trivial query in a scratch module proves the client binary runs AND its server JVM comes
# up -- the two distinct ways a glibc bazel can die on musl. Also proves the loading phase
# (package parsing) works, which is all `serve` asks of bazel. The server is shut down after
# so probe servers never linger into the measured phases.
#
# The probe query pulls Bazel's implicit module deps (rules_java etc.) from GitHub Releases, so
# a 5xx/timeout there is a network flake, not a musl incompatibility. Those failures are retried
# a few times before the flavor is declared broken; any other failure gives up immediately so a
# genuinely non-working binary still falls through to the next flavor quickly.
probe_bazel() {
    pd=/tmp/bazel-probe/ws
    plog=/tmp/bazel-probe.log
    attempt=1
    while :; do
        rm -rf /tmp/bazel-probe
        mkdir -p "$pd"
        printf 'module(name = "probe", version = "0.0.0")\n' > "$pd/MODULE.bazel"
        printf 'filegroup(name = "x")\n' > "$pd/BUILD.bazel"
        if (cd "$pd" && timeout 600 "$1" --output_user_root=/tmp/bazel-probe/root query //:x) > "$plog" 2>&1; then
            cat "$plog"
            (cd "$pd" && timeout 60 "$1" --output_user_root=/tmp/bazel-probe/root shutdown) || true
            return 0
        fi
        cat "$plog"
        if [ "$attempt" -ge 4 ] || ! grep -Eq 'Error downloading|GET returned 5[0-9][0-9]|Gateway Time-out|Connection reset|timed out|Unknown host' "$plog"; then
            return 1
        fi
        echo "WARN: bazel probe hit a transient download error (attempt $attempt/4); retrying in $((attempt * 15))s" >&2
        sleep $((attempt * 15))
        attempt=$((attempt + 1))
    done
}

BAZEL=""
FLAVOR=""

if [ -x "$STAGE/bazel-glibc" ]; then
    # The official client would exec its *embedded* (glibc) JDK for the server, which gcompat
    # generally cannot carry; the system bazelrc redirects the server to the musl JDK instead.
    # Startup options are honored from /etc/bazel.bazelrc, and this applies to every workspace
    # the serve subprocess queries in -- no per-checkout .bazelrc needed.
    printf 'startup --server_javabase=%s\n' "$JAVA_HOME" > /etc/bazel.bazelrc
    if probe_bazel "$STAGE/bazel-glibc"; then
        BAZEL="$STAGE/bazel-glibc"
        FLAVOR="official-glibc+gcompat"
    else
        echo "WARN: official (glibc) bazel does not run under gcompat; trying Alpine packages" >&2
    fi
fi

if [ -z "$BAZEL" ]; then
    for pkg in bazel8 bazel7; do
        apk add --no-cache "$pkg" >/dev/null 2>&1 || continue
        for bin in bazel bazel-8 bazel-7 bazel8 bazel7; do
            p=$(command -v "$bin" 2>/dev/null) || continue
            if probe_bazel "$p"; then
                BAZEL="$p"
                FLAVOR="apk-$pkg"
                break 2
            fi
        done
    done
fi

[ -n "$BAZEL" ] || {
    echo "ERROR: no working bazel on this musl userland (gcompat + Alpine packages both failed)" >&2
    exit 2
}
echo "== bazel flavor: $FLAVOR ($BAZEL)"
"$BAZEL" version 2>/dev/null | head -3 || true

# ------------------------------------------------------------------------------------------
# Run the harness. set +e so a failing (or OOM-mangled) run still yields the footprint data
# below -- when memory is the choke point, the failing run is the most interesting one.
# Real-repo mode is selected by REAL_REPO_URL (same contract as serve-stress-real.yml); the
# clone happens inside the container so checkout / bazel query cost lands under the 8 GiB cap.
# ------------------------------------------------------------------------------------------
set +e
if [ -n "${REAL_REPO_URL:-}" ]; then
    echo "== real-repo mode: $REAL_REPO_URL (${REAL_FROM:-?}..${REAL_TO:-?})"
    : "${REAL_FROM:?REAL_FROM required when REAL_REPO_URL is set}"
    : "${REAL_TO:?REAL_TO required when REAL_REPO_URL is set}"
    # Keep the `=` spelling for --real-clone-args: its value is itself a flag token
    # (`--depth=50`), and a space-separated form would be parsed as two options
    # (see serve-stress-real.yml).
    if [ -n "${REAL_CLONE_ARGS:-}" ]; then
        python3 "$STAGE/tools/serve_stress.py" \
            --skip-build \
            --bazel "$BAZEL" \
            --metrics-out "$STAGE/${OUT_PREFIX}-metrics.json" \
            --summary-out "$STAGE/${OUT_PREFIX}-summary.md" \
            --real-repo-url "$REAL_REPO_URL" \
            --real-from "$REAL_FROM" \
            --real-to "$REAL_TO" \
            --real-clone-args="${REAL_CLONE_ARGS}"
    else
        python3 "$STAGE/tools/serve_stress.py" \
            --skip-build \
            --bazel "$BAZEL" \
            --metrics-out "$STAGE/${OUT_PREFIX}-metrics.json" \
            --summary-out "$STAGE/${OUT_PREFIX}-summary.md" \
            --real-repo-url "$REAL_REPO_URL" \
            --real-from "$REAL_FROM" \
            --real-to "$REAL_TO"
    fi
else
    python3 "$STAGE/tools/serve_stress.py" \
        --skip-build \
        --bazel "$BAZEL" \
        --metrics-out "$STAGE/${OUT_PREFIX}-metrics.json" \
        --summary-out "$STAGE/${OUT_PREFIX}-summary.md" \
        ${QUICK:+--quick}
fi
rc=$?
set -e
echo "== harness exit code: $rc"

# ------------------------------------------------------------------------------------------
# Container resource footprint from the cgroup (v2) this container runs in: peak memory
# against the 8 GiB cap and the oom/oom_kill counters. memory.peak needs kernel >= 5.19;
# absent files degrade to null rather than failing the run.
# ------------------------------------------------------------------------------------------
python3 - "$STAGE" "$FLAVOR" "$rc" "$OUT_PREFIX" <<'EOF'
import json, os, sys

stage, flavor, rc, out_prefix = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]

def read(name):
    try:
        return open(os.path.join("/sys/fs/cgroup", name)).read().strip()
    except OSError:
        return None

events = {}
for line in (read("memory.events") or "").splitlines():
    key, _, val = line.partition(" ")
    events[key] = int(val)

def cpu_quota():
    # docker --cpus is a CFS quota, not an affinity mask, so os.cpu_count() still reports the
    # host's cores; the real limit is cgroup cpu.max ("<quota> <period>", quota "max" = none).
    raw = read("cpu.max") or ""
    quota, _, period = raw.partition(" ")
    try:
        return round(int(quota) / int(period), 2)
    except ValueError:
        return None

footprint = {
    "bazel_flavor": flavor,
    "harness_exit_code": rc,
    "cpu_quota": cpu_quota(),
    "cpus_visible": os.cpu_count(),
    "memory_max_bytes": read("memory.max"),
    "memory_peak_bytes": read("memory.peak"),
    "memory_current_bytes": read("memory.current"),
    "memory_events": events,
}
with open(os.path.join(stage, f"{out_prefix}-footprint.json"), "w") as f:
    json.dump(footprint, f, indent=2)

def gib(v):
    try:
        return f"{int(v) / (1 << 30):.2f} GiB"
    except (TypeError, ValueError):
        return "n/a"

section = [
    "",
    "## Container footprint (Alpine x86_64, 8 GiB cap)",
    "",
    "| bazel flavor | cpu quota | memory.max | memory.peak | oom | oom_kill |",
    "|---|---|---|---|---|---|",
    f"| {flavor} | {cpu_quota() or 'none'} (of {os.cpu_count()})"
    f" | {gib(read('memory.max'))} | {gib(read('memory.peak'))}"
    f" | {events.get('oom', 0)} | {events.get('oom_kill', 0)} |",
    "",
]
# Append so it lands under the harness's summary; if the harness died before writing one,
# this creates the file so the CI step summary still shows the environment numbers.
with open(os.path.join(stage, f"{out_prefix}-summary.md"), "a") as f:
    f.write("\n".join(section))
print("\n".join(section))
EOF

exit $rc
