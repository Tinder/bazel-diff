def _impl(ctx):
    return [DefaultInfo(files = depset(ctx.files.srcs))]

_sample_library = rule(implementation = _impl, attrs = {
    "srcs": attr.label_list(allow_files = True),
    "_owner_tool": attr.label(default = Label("//:owner_tool")),
})

def sample_library(name, **kwargs):
    _sample_library(name = name, **kwargs)
