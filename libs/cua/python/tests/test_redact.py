"""`str()` of an SDK record never shows a secret it carries."""

from __future__ import annotations

import inspect
import re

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

    secret = re.compile(r"token|ticket|password|secret_access_key|headers|vars")
    missing = [
        f"{name}.{field}"
        for name, cls in _records()
        for field, p in inspect.signature(cls.__init__).parameters.items()
        if (secret.fullmatch(field) or (field == "env" and "dict" in str(p.annotation)))
        and field not in SECRET_FIELDS.get(name, ())
    ]
    assert missing == []
