"""Data models for the app catalog."""

from __future__ import annotations

import re
from datetime import datetime
from typing import Annotated, Any, Literal, Optional

from pydantic import AfterValidator, BaseModel, Field, field_validator, model_validator

_APP_ID_RE = re.compile(r"[a-z0-9][a-z0-9-]{0,63}")


def validate_app_id(app_id: Any) -> str:
    """Return ``app_id`` if it is a slug; ``ValueError`` otherwise.

    IDs can come from scraped web pages and become directory names.
    """
    if not isinstance(app_id, str) or not _APP_ID_RE.fullmatch(app_id):
        raise ValueError(
            f"invalid app id {app_id!r}: use 1 to 64 lowercase letters, digits and hyphens, "
            "starting with a letter or digit"
        )
    return app_id


def app_id_of(entry: dict) -> str:
    """The validated ID of a catalog entry, made from its name when it has none."""
    if "id" in entry:
        return validate_app_id(entry["id"])
    name = str(entry.get("name", "")).lower().replace("+", "-plus").replace("#", "-sharp")
    return validate_app_id(re.sub(r"[^a-z0-9]+", "-", name).strip("-")[:64])


AppId = Annotated[str, AfterValidator(validate_app_id)]


class PinnedDownload(BaseModel):
    """What an install script downloads. A ``download_hash`` is the SHA-256 the
    file must have; see :mod:`cua_sandbox_apps.downloads` for the check."""

    download_url: Optional[str] = None
    download_hash: Optional[str] = None

    @field_validator("download_hash")
    @classmethod
    def _sha256(cls, value: Optional[str]) -> Optional[str]:
        if value is None:
            return None
        digest = value.lower().removeprefix("sha256:")
        if not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise ValueError(f"download_hash {value!r} is not a SHA-256 of 64 hex digits")
        return digest

    @model_validator(mode="after")
    def _hash_of_a_file(self) -> PinnedDownload:
        # Printable ASCII without spaces, as in every valid URL.
        if self.download_hash and not re.fullmatch(r"https://[!-~]+", self.download_url or ""):
            raise ValueError("a download_hash needs the https download_url of the file")
        return self


class InstallMethod(PinnedDownload):
    """Per-OS installation metadata and script references."""

    os: Literal["linux", "windows", "macos", "android"]
    package_manager: Optional[str] = None
    package_id: Optional[str] = None
    install_script: str  # relative path: "linux/install.sh"
    launch_script: str  # relative path: "linux/launch.sh"
    test_file: str  # relative path: "linux/test_install.py"
    install_dir: Optional[str] = None
    binary_path: Optional[str] = None
    dependencies: list[str] = Field(default_factory=list)
    post_install_commands: list[str] = Field(default_factory=list)
    verified: bool = False
    evidence_screenshot: Optional[str] = None
    last_verified: Optional[datetime] = None


class AppEntry(BaseModel):
    """A single software application in the catalog."""

    # Identity
    id: AppId  # slug: "blender"
    name: str  # "Blender"
    description: str = ""
    website: str = ""
    icon_url: Optional[str] = None

    # Classification
    categories: list[str] = Field(default_factory=list)
    tags: list[str] = Field(default_factory=list)
    soc_groups: list[str] = Field(default_factory=list)

    # Availability
    os_support: list[Literal["linux", "windows", "macos", "android"]] = Field(default_factory=list)
    # True if a CUA agent would need to pay (credit card / subscription) to
    # fully exercise the app's core UI. Free tiers, trials, OSS = False.
    requires_payment: bool = False
    # True if the software is Free & Open Source (MIT, Apache, GPL, etc.)
    foss: bool = False
    # Public source repo URL if available (e.g. "https://github.com/godotengine/godot")
    gh_repo: Optional[str] = None
    self_hostable: bool = False
    requires_hardware: bool = False

    # Install info per OS
    install_methods: dict[str, InstallMethod] = Field(default_factory=dict)

    # GDP attribution
    estimated_gdp_usd: Optional[float] = None

    # Replica mode: for clones of proprietary services with /gym endpoints
    app_type: Optional[Literal["native", "webapp", "library", "replica"]] = None
    replica_source: Optional[str] = None  # e.g. "venmo-clone"
    replica_gym_url: Optional[str] = None  # e.g. "http://localhost:5000/gym"
    real_app_name: Optional[str] = None  # e.g. "Venmo"
    real_app_docs: list[str] = Field(default_factory=list)
    upload_files: list[dict] = Field(default_factory=list)  # [{local_dir, sandbox_path}]

    # Provenance
    discovered_via: str = "unknown"
    verified: bool = False
