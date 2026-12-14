def _hub_impl(ctx):
    ctx.file("BUILD.bazel", 'filegroup(name="pkg", srcs=["revision.txt"], visibility=["//visibility:public"])')
    ctx.file("revision.txt", ctx.attr.revision)

_hub = repository_rule(implementation = _hub_impl, attrs = {"lock": attr.label(), "revision": attr.string()})

def _impl(ctx):
    for mod in ctx.modules:
        for hub in mod.tags.hub:
            _hub(name = hub.name, lock = hub.lock, revision = ctx.read(hub.lock))

pip = module_extension(implementation = _impl, tag_classes = {"hub": tag_class(attrs = {"name": attr.string(), "lock": attr.label()})})
