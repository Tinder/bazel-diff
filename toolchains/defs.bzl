"""Builds a binary with bazel-diff's own toolchains, wherever it is built from.

MODULE.bazel registers the Rust and LLVM toolchains with `dev_dependency = True`,
so they apply only when bazel-diff is the root module. A module that registers
toolchains for types it does not own (rules_rust's, rules_cc's) imposes them on
every build of every dependent, which the Bazel Central Registry rejects
(bazelbuild/bazel#32428).

A dependent still has to be able to `bazel run @bazel-diff//:bazel-diff` without
registering a Rust toolchain of its own. `with_bazel_diff_toolchains` therefore
builds its binary under a transition that adds the same toolchains to
`--extra_toolchains`: they reach bazel-diff's own crates and nothing else in the
dependent's build.
"""

# Keep in sync with register_toolchains in MODULE.bazel. Every Linux/macOS
# exec-to-target pair llvm declares; Windows uses the local Visual Studio.
_LLVM_OS_ARCH = [
    "linux_aarch64",
    "linux_x86_64",
    "macos_aarch64",
    "macos_x86_64",
]

_LLVM_TOOLCHAINS = [
    str(Label("@llvm//toolchain:{}_to_{}".format(exec, target)))
    for exec in _LLVM_OS_ARCH
    for target in _LLVM_OS_ARCH
]

# "@bd_rust//..." is a pattern, not a label, and a dependent cannot resolve the
# apparent name, so derive the pattern from a label Bazel resolves here.
_RUST_TOOLCHAINS = str(Label("@bd_rust//:all")).removesuffix(":all") + "..."

_EXTRA_TOOLCHAINS = "//command_line_option:extra_toolchains"

def _toolchains_transition_impl(settings, _attr):
    # Bazel gives later --extra_toolchains entries precedence, so toolchains the
    # user passes on the command line still win over these.
    ours = [_RUST_TOOLCHAINS] + _LLVM_TOOLCHAINS
    theirs = [t for t in settings[_EXTRA_TOOLCHAINS] if t not in ours]
    return {_EXTRA_TOOLCHAINS: ours + theirs}

_toolchains_transition = transition(
    implementation = _toolchains_transition_impl,
    inputs = [_EXTRA_TOOLCHAINS],
    outputs = [_EXTRA_TOOLCHAINS],
)

def _with_bazel_diff_toolchains_impl(ctx):
    binary = ctx.attr.binary[0]
    built = ctx.executable.binary
    extension = "." + built.extension if built.extension else ""
    executable = ctx.actions.declare_file(ctx.label.name + extension)

    # Bazel copies instead of symlinking on platforms without symlink support
    # (Windows, unless --windows_enable_symlinks).
    ctx.actions.symlink(
        output = executable,
        target_file = built,
        is_executable = True,
    )
    return [DefaultInfo(
        executable = executable,
        files = depset([executable]),
        runfiles = ctx.runfiles().merge(binary[DefaultInfo].default_runfiles),
    )]

with_bazel_diff_toolchains = rule(
    implementation = _with_bazel_diff_toolchains_impl,
    doc = "Republishes `binary`, built with the toolchains bazel-diff pins.",
    attrs = {
        "binary": attr.label(
            mandatory = True,
            executable = True,
            cfg = _toolchains_transition,
            doc = "The binary to build.",
        ),
    },
    executable = True,
)
