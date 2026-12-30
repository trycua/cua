"""Configuration module for cua-bench."""

from .loader import ConfigLoader, detect_env_type
from .schema import (
    AgentConfig,
    AgentsConfig,
    ConfigError,
    CuaConfig,
    CustomAgentEntry,
    DefaultsConfig,
)

__all__ = [
    "ConfigLoader",
    "detect_env_type",
    "AgentConfig",
    "AgentsConfig",
    "ConfigError",
    "CuaConfig",
    "CustomAgentEntry",
    "DefaultsConfig",
]
