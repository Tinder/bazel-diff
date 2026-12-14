def _impl(ctx):
    ctx.file("BUILD.bazel", 'alias(name="pkg", actual="{}", visibility=["//visibility:public"])'.format(ctx.attr.target))

bridge = repository_rule(implementation = _impl, attrs = {"target": attr.label(mandatory = True)})
