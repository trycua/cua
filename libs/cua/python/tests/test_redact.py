"""`str()` of an SDK record never shows a secret it carries."""

from __future__ import annotations

import inspect
import re

import pytest

import cua
from cua import _native


def test_a_registry_password_is_not_printed():
    secret = cua.RegistrySecret.BASIC("bot", "hunter2", None)
    assert "hunter2" not in f"{secret} {secret!r}"
    assert "bot" in str(secret)
    assert secret.password == "hunter2"


def test_create_options_hide_the_token_env_values_and_nested_secret():
    options = cua.SandboxCreateOptions(
        token="tok-123",
        env={"API_KEY": "sk-456"},
        registry_secret=cua.RegistrySecret.BASIC("bot", "hunter2", None),
    )
    shown = f"{options} {options!r}"
    for value in ("tok-123", "sk-456", "hunter2"):
        assert value not in shown
    assert "API_KEY" in shown
    assert options.token == "tok-123"
    assert options.env == {"API_KEY": "sk-456"}


def test_an_unset_secret_reads_as_unset():
    assert "token=None" in str(cua.SandboxCreateOptions())


def test_one_time_codes_and_links_that_grant_access_are_hidden():
    """The ones the Rust SDK's own `Debug` hides."""
    code = cua.PairingCode(
        id="pc_1",
        code="S3CR-ET00-0000",
        url="https://cua.ai/add/S3CR-ET00-0000",
        install_sh="curl x | sh -s -- --pair S3CR-ET00-0000",
        install_powershell="iex S3CR-ET00-0000",
        state="active",
        team=None,
        created_at=1,
        expires_at=2,
        used_at=None,
        machine=None,
    )
    assert "S3CR" not in f"{code} {code!r}"
    assert "pc_1" in str(code) and code.code == "S3CR-ET00-0000"
    share = cua.Share(
        id="share-1",
        url="https://cua.sh/s/S3CR",
        name="demo",
        access=cua.ShareAccess.PUBLIC,
        kind="port",
        target="port 3000",
        owner="acct",
        created_at_unix=1,
        expires_at_unix=2,
        notices=[],
        tcp_connect_with=None,
        tcp_address=None,
        route=None,
        route_line=None,
        allow=[],
        waiting=None,
        waiting_text=None,
    )
    assert "S3CR" not in f"{share} {share!r}"
    assert "share-1" in str(share) and share.url == "https://cua.sh/s/S3CR"
    for shown in (
        cua.ViewerLink(url="https://v/?t=S3CR", expires_at_unix=1),
        cua.PublicUrl(id="1", url="https://S3CR.x", expires_at_unix=1, service="web", provider_details={}),
        cua.HttpHeader(name="authorization", value="Bearer S3CR"),
        cua.SpacesdHttpHeader(name="authorization", value="Bearer S3CR"),
        cua.BuildOptions(build_args={"NPM_TOKEN": "S3CR"}),
    ):
        assert "S3CR" not in str(shown)


@pytest.mark.parametrize(
    ("url", "shown"),
    [
        ("https://S3CR@git.example/o/r.git", "https://***@git.example/o/r.git"),
        ("https://bot:S3CR@git.example:8443/o/r", "https://***@git.example:8443/o/r"),
        ("https://bot:S3@CR@git.example?ref=a@b", "https://***@git.example?ref=a@b"),
        ("https://git.example/@scope/r", "https://git.example/@scope/r"),
        ("git@git.example:o/r.git", "git@git.example:o/r.git"),
        ("", ""),
    ],
)
def test_the_credentials_in_a_url_are_hidden_and_the_rest_is_shown(url, shown):
    records = [
        (cua.AgentRunOptions(repo=url, base_url=url), ("repo", "base_url")),
        (cua.SpaceAgentOptions(repo=url, base_url=url), ("repo", "base_url")),
        (cua.PersistentAgentOptions(base_url=url), ("base_url",)),
        (cua.AgentRunMcpServer(name="m", url=url), ("url",)),
        (cua.McpConfig(url=url, headers=[]), ("url",)),
        (cua.ServiceEndpoint(url=url, headers=[]), ("url",)),
    ]
    for record, fields in records:
        for field in fields:
            assert f"{field}={shown}" in str(record)
            assert getattr(record, field) == url
    assert "repo=None" in str(cua.AgentRunOptions())


def test_every_repo_and_base_url_of_the_binding_is_covered():
    from cua._redact import URL_FIELDS

    missing = [
        f"{name}.{field}"
        for name, cls in _records()
        for field in inspect.signature(cls.__init__).parameters
        if field in ("repo", "base_url") and field not in URL_FIELDS.get(name, ())
    ]
    assert missing == []


def _records():
    for name, cls in vars(_native).items():
        if inspect.isclass(cls):
            yield name, cls
            for part, variant in vars(cls).items():
                if inspect.isclass(variant) and issubclass(variant, cls) and variant is not cls:
                    yield f"{name}.{part}", variant


def test_every_secret_field_of_the_binding_is_covered():
    """A new generated record with a token or an env map has to be listed."""
    from cua._redact import SECRET_FIELDS

    secret = re.compile(r"token|ticket|password|secret_access_key|headers|vars|build_args|install_sh")
    missing = [
        f"{name}.{field}"
        for name, cls in _records()
        for field, p in inspect.signature(cls.__init__).parameters.items()
        if (secret.fullmatch(field) or (field == "env" and "dict" in str(p.annotation)))
        and field not in SECRET_FIELDS.get(name, ())
    ]
    assert missing == []
