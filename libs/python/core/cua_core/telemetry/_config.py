"""Shared telemetry enablement rules for every Cua Python library.

Telemetry is OFF when any of these hold:

* ``DO_NOT_TRACK`` is set to a non-empty value other than ``0``
* ``CUA_TELEMETRY`` is set to anything but ``1``/``true``/``yes``/``on``
* legacy ``CUA_TELEMETRY_ENABLED`` is ``0``/``false``/``no``/``off``
* legacy ``CUA_TELEMETRY_DISABLED`` is truthy
* the machine setting is off: ``[telemetry] enabled = "off"`` in
  ``$CUA_HOME/config.toml`` (default ``~/.cua/config.toml``), which
  ``cua telemetry off`` and the Cua Spaces app write; ``CUA_TELEMETRY=1``
  still wins over it, as in every other Cua program. The file may hold an
  opt-out, so one that cannot be read or parsed, or a value that is neither
  on nor off, counts as off

``enable``/``enabled`` and ``disable``/``disabled`` are accepted for on and off.

In CI (``CI``, ``GITHUB_ACTIONS``, ...) telemetry defaults to OFF unless
``CUA_TELEMETRY`` is explicitly ``1``/``true``/``yes``/``on``. Otherwise it
defaults to ON.
"""

from __future__ import annotations

import os
import re
import tomllib
from pathlib import Path
from typing import Any, Mapping, Optional

_FALSY = {"0", "false", "no", "off", "disable", "disabled"}
_TRUTHY = {"1", "true", "yes", "on", "enable", "enabled"}

CI_ENV_VARS = (
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "BUILDKITE",
    "CIRCLECI",
    "JENKINS_URL",
    "TF_BUILD",
    "CONTINUOUS_INTEGRATION",
    "TEAMCITY_VERSION",
    "TRAVIS",
    "APPVEYOR",
    "BITBUCKET_BUILD_NUMBER",
    "CODEBUILD_BUILD_ID",
    "DRONE",
    "HUDSON_URL",
)


def _norm(value: Optional[str]) -> str:
    return (value or "").strip().lower()


def is_ci(env: Optional[Mapping[str, str]] = None) -> bool:
    """True when the process looks like it runs in a CI system."""
    env = os.environ if env is None else env
    for name in CI_ENV_VARS:
        value = _norm(env.get(name))
        if value and value not in _FALSY:
            return True
    return False


def _config_home(env: Mapping[str, str]) -> Optional[Path]:
    home = (env.get("CUA_HOME") or "").strip()
    if home:
        return Path(home)
    for name in ("HOME", "USERPROFILE"):
        user_home = (env.get(name) or "").strip()
        if user_home:
            return Path(user_home) / ".cua"
    # A service or container may run without HOME; the account still has one,
    # and the opt-out may be in it.
    try:
        import pwd

        return Path(pwd.getpwuid(os.getuid()).pw_dir) / ".cua"
    except (ImportError, KeyError):
        return None


def _switch(value: Any) -> bool:
    """A value of the config file; one that is neither on nor off is off."""
    if isinstance(value, str):
        return _norm(value) in _TRUTHY
    return isinstance(value, int) and value != 0  # bool is an int


def machine_setting(env: Optional[Mapping[str, str]] = None) -> Optional[bool]:
    """The ``[telemetry] enabled`` value in ``$CUA_HOME/config.toml``, if set
    (``telemetry = "off"`` works too).

    This is the machine-wide switch the ``cua`` CLI and the Cua Spaces app
    write. ``$CUA_HOME`` and the home directory are read from ``env``. A file
    that exists but cannot be read or parsed is off.
    """
    env = os.environ if env is None else env
    home = _config_home(env)
    if home is None:
        return None
    try:
        with open(home / "config.toml", "rb") as f:
            doc = tomllib.load(f)
    except FileNotFoundError:
        return None
    except (OSError, ValueError, RecursionError):
        return False
    if "telemetry" not in doc:
        return None
    telemetry = doc["telemetry"]
    if not isinstance(telemetry, dict):
        return _switch(telemetry)
    return _switch(telemetry["enabled"]) if "enabled" in telemetry else None


def telemetry_enabled_from_env(env: Optional[Mapping[str, str]] = None) -> bool:
    """Apply the Cua telemetry enablement rules to ``env`` (default ``os.environ``)."""
    env = os.environ if env is None else env

    dnt = _norm(env.get("DO_NOT_TRACK"))
    if dnt and dnt != "0":
        return False

    cua = _norm(env.get("CUA_TELEMETRY"))
    if cua and cua not in _TRUTHY:
        return False
    if _norm(env.get("CUA_TELEMETRY_ENABLED")) in _FALSY:
        return False
    if _norm(env.get("CUA_TELEMETRY_DISABLED")) in _TRUTHY:
        return False

    if cua:
        return True
    machine = machine_setting(env)
    if machine is not None:
        return machine
    if is_ci(env):
        return False
    return True


_SAFE_SEGMENT = re.compile(r"^[A-Za-z0-9._:@\-]+$")

# Ids that name an account: OpenAI fine-tunes (``ft:<base>:<org>:<suffix>:<id>``)
# and AWS ARNs (``arn:aws:bedrock:<region>:<account id>:...``).
_ACCOUNT_SEGMENT = re.compile(r"^(ft|arn):", re.IGNORECASE)

# Provider prefixes that may appear before a "/" in a model id (LiteLLM and
# Cua routing prefixes). Anything else before a "/" may be a user or org name.
KNOWN_MODEL_PROVIDERS = frozenset(
    {
        "anthropic",
        "openai",
        "azure",
        "azure_ai",
        "gemini",
        "google",
        "vertex_ai",
        "bedrock",
        "openrouter",
        "ollama",
        "ollama_chat",
        "huggingface",
        "huggingface-local",
        "mlx",
        "together_ai",
        "groq",
        "mistral",
        "deepseek",
        "xai",
        "fireworks_ai",
        "cohere",
        "cua",
        "omniparser",
        "moondream3",
        "human",
        "hosted_vllm",
        "vllm",
    }
)


def _sanitize_model_part(part: str) -> str:
    segments = part.split("/")
    if not all(seg and _SAFE_SEGMENT.match(seg) for seg in segments):
        return "custom"
    names_account = any(_ACCOUNT_SEGMENT.match(seg) for seg in segments)
    if len(segments) == 1:
        return "custom" if names_account else part
    provider = segments[0].lower()
    if provider not in KNOWN_MODEL_PROVIDERS:
        return "custom"
    if len(segments) == 2 and not names_account:
        return part
    # provider/org/model: org may be a private user or organisation name.
    return f"{segments[0]}/custom"


def sanitize_model_name(model: Optional[str], max_len: int = 64) -> Optional[str]:
    """Return a telemetry-safe model label.

    Plain ids (``gpt-4o``) and ``<known-provider>/<model>`` ids
    (``anthropic/claude-sonnet-4-5``) are kept. Composed ids
    (``omniparser+openai/gpt-4o``) are sanitized per part. Anything path-like
    (leading ``/``, ``~`` or ``.``, a backslash, ``://``), with an unknown
    prefix before ``/``, with unusual characters, or longer than ``max_len``
    becomes ``"custom"``. ``provider/org/model`` becomes ``provider/custom``.
    Fine-tune ids and ARNs name the account of the user and become ``custom`` too.
    """
    if model is None:
        return None
    text = str(model).strip()
    if not text:
        return None
    if len(text) > max_len or "\\" in text or "://" in text:
        return "custom"
    if text.startswith(("/", "~", ".")):
        return "custom"
    return "+".join(_sanitize_model_part(p) for p in text.split("+"))
