"""The legacy QEMU artifact helpers' reference parser (qemu_builder push/pull).

What an image is (kind, variant, OS) is resolved natively: see
libs/cua/crates/cua-image (resolve, detect) and tests/test_image_resolve.py.
"""

from __future__ import annotations

import pytest
from cua_sandbox.registry.ref import format_ref, parse_ref

SHA256 = "sha256:" + "a" * 64
SHA512 = "sha512:" + "b" * 128

# ═════════════════════════════════════════════════════════════════════════════
# parse_ref
# ═════════════════════════════════════════════════════════════════════════════


class TestParseRef:
    def test_full_ref(self):
        assert parse_ref("ghcr.io/trycua/macos-sequoia-cua:latest") == (
            "ghcr.io",
            "trycua",
            "macos-sequoia-cua",
            "latest",
        )

    def test_org_name(self):
        assert parse_ref("acme/desktop:v2") == ("ghcr.io", "acme", "desktop", "v2")

    def test_short_name(self):
        assert parse_ref("linux") == ("ghcr.io", "trycua", "linux", "latest")

    def test_short_name_with_tag(self):
        assert parse_ref("linux:24.04") == ("ghcr.io", "trycua", "linux", "24.04")

    def test_registry_port(self):
        parts = ("localhost:5000", "acme", "desktop")
        assert parse_ref("localhost:5000/acme/desktop") == (*parts, "latest")
        assert parse_ref("localhost:5000/acme/desktop:v2") == (*parts, "v2")

    def test_nested_name(self):
        assert parse_ref("ghcr.io/acme/team/desktop:v2") == (
            "ghcr.io",
            "acme",
            "team/desktop",
            "v2",
        )

    def test_docker_hub(self):
        assert parse_ref("docker.io/acme/desktop")[0] == "registry-1.docker.io"

    @pytest.mark.parametrize("digest", [SHA256, SHA512])
    @pytest.mark.parametrize("tag", ["", ":v2"])
    def test_digest(self, digest, tag):
        parts = parse_ref(f"ghcr.io/acme/desktop{tag}@{digest}")
        assert parts == ("ghcr.io", "acme", "desktop", digest)
        assert format_ref(*parts) == f"ghcr.io/acme/desktop@{digest}"
        assert parse_ref(format_ref(*parts)) == parts

    def test_short_digest_ref(self):
        assert parse_ref(f"linux@{SHA256}") == ("ghcr.io", "trycua", "linux", SHA256)

    def test_format_tag(self):
        assert format_ref("ghcr.io", "acme", "desktop", "v2") == "ghcr.io/acme/desktop:v2"

    @pytest.mark.parametrize(
        "ref",
        [
            "",
            ":v2",
            "..",
            "../..:v2",
            "ghcr.io/../desktop:v2",
            "ghcr.io/acme/..:v2",
            "ghcr.io/acme/../../../desktop:v2",
            "ghcr.io/acme/./desktop",
            "../acme/desktop",
            "/acme/desktop",
            "/etc",
            "//acme/desktop",
            "ghcr.io//desktop",
            "ghcr.io/acme/desktop/",
            "ghcr.io/acme/desktop:",
            "ghcr.io/acme/desktop:..",
            "ghcr.io/acme/desktop:.hidden",
            "ghcr.io/acme/desktop:../../x",
            "ghcr.io/acme/desktop:a:b",
            "ghcr.io/acme/desktop:" + "a" * 129,
            "ghcr.io/acme/desk\0top",
            "ghcr.io/acme/desktop\n",
            "ghcr.io/acme/desktop:v2\n",
            "ghcr.io/acme/desk top",
            "ghcr.io/acme/desk\\top",
            "ghcr.io/acme/desktop?x=1",
            "ghcr.io/acme/desk%2e%2etop",
            "ghcr.io/Acme/desktop",
            "ghcr.io/acme/-desktop",
            "user@ghcr.io/acme/desktop",
            "ghcr.io:port/acme/desktop",
            "ghcr.io/acme/" + "a" * 255,
            "ghcr.io/acme/desktop@",
            "ghcr.io/acme/desktop@v2",
            "ghcr.io/acme/desktop@sha256:abc",
            "ghcr.io/acme/desktop@sha256:" + "A" * 64,
            "ghcr.io/acme/desktop@sha256:" + "a" * 65,
            "ghcr.io/acme/desktop@md5:" + "a" * 32,
            f"ghcr.io/acme/desktop@{SHA256}/../x",
            f"ghcr.io/acme/desktop@{SHA256}@{SHA256}",
        ],
    )
    def test_invalid_refs_are_refused(self, ref):
        with pytest.raises(ValueError, match="Invalid image reference"):
            parse_ref(ref)
