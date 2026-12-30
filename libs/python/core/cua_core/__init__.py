"""Core functionality shared across Cua components."""

from importlib.metadata import PackageNotFoundError, version

try:
    __version__ = version("cua-core")
except PackageNotFoundError:  # run from a source tree that is not installed
    __version__ = "unknown"

from cua_core.http import CUA_CLIENT_VERSION_HEADER, cua_version_headers
