def _tool_data_repo_impl(rctx):
    rctx.file("version.txt", "tool version {}\n".format(rctx.attr.version))
    rctx.file("BUILD.bazel", 'exports_files(["version.txt"])\n')

_tool_data_repo = repository_rule(
    implementation = _tool_data_repo_impl,
    attrs = {"version": attr.string(mandatory = True)},
)

def _tool_data_impl(mctx):
    versions = [tag.version for mod in mctx.modules for tag in mod.tags.version]
    _tool_data_repo(name = "tool_data", version = versions[0])

tool_data = module_extension(
    implementation = _tool_data_impl,
    tag_classes = {"version": tag_class(attrs = {"version": attr.string(mandatory = True)})},
)
