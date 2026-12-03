_SDK_TYPE = Label("//:fixture_sdk_type")

def _sdk_impl(ctx):
    return [platform_common.ToolchainInfo(revision = ctx.attr.revision)]

sdk_info = rule(
    implementation = _sdk_impl,
    attrs = {"revision": attr.string(mandatory = True)},
)

def _with_sdk_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.toolchains[_SDK_TYPE].revision)
    return [DefaultInfo(files = depset([out]))]

with_sdk = rule(
    implementation = _with_sdk_impl,
    attrs = {"_marker": attr.label(default = Label("//:marker"))},
    toolchains = [_SDK_TYPE],
)
