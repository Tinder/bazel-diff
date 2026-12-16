def _package_impl(ctx):
    ctx.file("BUILD.bazel", """
package(default_visibility = ["//visibility:public"])
filegroup(name = "library", srcs = ["payload.txt"] + %s)
""" % repr(ctx.attr.deps))
    ctx.file("payload.txt", ctx.attr.revision)

_package = repository_rule(
    implementation = _package_impl,
    attrs = {"revision": attr.string(), "deps": attr.string_list()},
)

def _packages_impl(ctx):
    root = [module for module in ctx.modules if module.is_root][0]
    revision = ctx.read(root.tags.configure[0].revision).strip()
    _package(name = "go_package", revision = "go", deps = ["@private_bridge//:library"])
    _package(name = "private_bridge", revision = "bridge", deps = ["@private_spoke//:library", "@dep_rules//:many_selects"])
    _package(name = "private_spoke", revision = revision)
    _package(name = "stable_package", revision = "stable")

_configure = tag_class(attrs = {"revision": attr.label(mandatory = True)})

packages = module_extension(
    implementation = _packages_impl,
    tag_classes = {"configure": _configure},
)

def _sdk_repo_impl(ctx):
    ctx.file("BUILD.bazel", """
load("@dep_rules//:rules.bzl", "sdk_info")
sdk_info(name = "sdk", revision = %s)
toolchain(
    name = "registered",
    toolchain = ":sdk",
    toolchain_type = "@dep_rules//:fixture_sdk_type",
)
""" % repr(ctx.attr.revision))

_sdk_repo = repository_rule(
    implementation = _sdk_repo_impl,
    attrs = {"revision": attr.string()},
)

def _go_sdk_impl(ctx):
    root = [module for module in ctx.modules if module.is_root][0]
    _sdk_repo(name = "fixture_sdk", revision = ctx.read(root.tags.configure[0].revision).strip())

go_sdk = module_extension(
    implementation = _go_sdk_impl,
    tag_classes = {"configure": _configure},
)
