def _rbe_platform_repo_impl(rctx):
    profile = rctx.getenv("CODEX_RBE_RESOURCE_PROFILE", "auto")
    if profile not in ["auto", "large"]:
        fail("Unknown BuildBuddy resource profile: {} (expected auto or large)".format(profile))
    resource_properties = ""
    if profile == "large":
        resource_properties = '\n        "EstimatedCPU": "8",\n        "EstimatedMemory": "32GB",'

    arch = rctx.os.arch
    user_properties = ""
    if arch in ["x86_64", "amd64"]:
        cpu = "x86_64"
        exec_arch = "amd64"
        image = "gcr.io/flame-public/rbe-ubuntu24-04@sha256:5f0c01e5f6d79e58d7a996330de33aa38ce599bf8431eaf27521e7602daadf50"

        # Match the unprivileged UID and GID of the previous Ubuntu image.
        user_properties = '\n        "dockerUser": "1000:1000",\n        "nonroot-workspace": "true",'
    elif arch in ["aarch64", "arm64"]:
        cpu = "aarch64"
        exec_arch = "arm64"
        image = "docker.io/mbolin491/codex-bazel@sha256:136487cc4b7cf6f1021816ca18ed00896daed98404ea91dc4d6dd9e9d1cf9564"
    else:
        fail("Unsupported host arch for rbe platform: {}".format(arch))

    rctx.file("BUILD.bazel", """\
platform(
    name = "rbe_platform",
    constraint_values = [
        "@platforms//cpu:{cpu}",
        "@platforms//os:linux",
        "@bazel_tools//tools/cpp:clang",
        "@llvm//constraints/libc:gnu.2.28",
    ],
    exec_properties = {{
        "container-image": "docker://{image}",
        "Arch": "{arch}",
        "OSFamily": "Linux",{resource_properties}{user_properties}
    }},
    visibility = ["//visibility:public"],
)
""".format(
        cpu = cpu,
        arch = exec_arch,
        image = image,
        resource_properties = resource_properties,
        user_properties = user_properties,
    ))

rbe_platform_repository = repository_rule(
    implementation = _rbe_platform_repo_impl,
    doc = "Sets up a platform for remote builds with an Arch exec_property matching the host.",
)
