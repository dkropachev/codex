"""Expose the Ubuntu 24.04 bubblewrap executable as a Bazel test fixture."""

def _extract(ctx):
    ctx.download_and_extract(
        url = ctx.attr.url,
        sha256 = ctx.attr.sha256,
        type = "deb",
    )
    ctx.extract("data.tar.zst")
    ctx.file("BUILD.bazel", 'exports_files(["usr/bin/bwrap"])')
    return ctx.repo_metadata(reproducible = True)

managed_tcp_test_bwrap = repository_rule(
    implementation = _extract,
    attrs = {
        "url": attr.string(mandatory = True),
        "sha256": attr.string(mandatory = True),
    },
)
