def _archive_impl(rctx):
    rctx.file("BUILD.bazel", 'exports_files(["lib.txt"])')
    rctx.file("lib.txt", rctx.attr.version + rctx.read(rctx.attr.patch))

archive = repository_rule(
    implementation = _archive_impl,
    attrs = {
        "patch": attr.label(),
        "version": attr.string(),
    },
)

def _wrapper_impl(rctx):
    rctx.file("BUILD.bazel", """alias(
    name = "lib",
    actual = "@patched//:lib.txt",
    visibility = ["//visibility:public"],
)
""")

wrapper = repository_rule(implementation = _wrapper_impl)
