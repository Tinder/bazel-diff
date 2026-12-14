_TOOLCHAIN_TYPE = "//toolchain:toolchain_type"

def _demo_toolchain_impl(ctx):
    return [platform_common.ToolchainInfo(data = ctx.file.data)]

demo_toolchain = rule(
    implementation = _demo_toolchain_impl,
    attrs = {"data": attr.label(allow_single_file = True, mandatory = True)},
)

def _reader_impl(ctx):
    data = ctx.toolchains[_TOOLCHAIN_TYPE].data
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.symlink(output = out, target_file = data)
    return [DefaultInfo(files = depset([out]))]

# No label attribute names the toolchain, so `bazel query` shows no edge to it.
reader = rule(
    implementation = _reader_impl,
    toolchains = [_TOOLCHAIN_TYPE],
)
