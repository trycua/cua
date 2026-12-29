"""
Checkpoint utilities for the Tinker RL training loop.
"""

from __future__ import annotations

import json
import os
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Optional

if TYPE_CHECKING:
    from tinker import TrainingClient


# ---------------------------------------------------------------------------
# Data types
# ---------------------------------------------------------------------------


@dataclass
class CheckpointInfo:
    """Metadata returned by ``get_last_checkpoint``."""

    state_path: str
    epoch: int


# ---------------------------------------------------------------------------
# Manifest
# ---------------------------------------------------------------------------


def _read_manifest(manifest_path: Path) -> list[dict]:
    """Return the saved checkpoints, oldest first.

    Raises ``RuntimeError`` when the file exists but cannot be read. Treating it as
    empty would restart training from scratch and overwrite the checkpoint history.
    """
    if not manifest_path.exists():
        return []
    try:
        manifest = json.loads(manifest_path.read_text())
    except (OSError, ValueError) as exc:
        raise RuntimeError(f"Cannot read checkpoint manifest {manifest_path}: {exc}") from exc
    if not isinstance(manifest, list) or not all(
        isinstance(entry, dict) and isinstance(entry.get("state_path"), str) for entry in manifest
    ):
        raise RuntimeError(f"Checkpoint manifest {manifest_path} is not a list of checkpoints")
    return manifest


def _write_manifest(manifest_path: Path, manifest: list[dict]) -> None:
    """Replace the manifest in one step, so an interrupted write keeps the old one."""
    fd, tmp = tempfile.mkstemp(dir=manifest_path.parent, prefix=".checkpoints-", suffix=".json")
    try:
        with os.fdopen(fd, "w") as f:
            json.dump(manifest, f, indent=2)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, manifest_path)
    except BaseException:
        os.unlink(tmp)
        raise


# ---------------------------------------------------------------------------
# Save
# ---------------------------------------------------------------------------


def save_checkpoint(
    training_client: "TrainingClient",
    name: str,
    log_path: str,
    *,
    kind: str = "state",
    loop_state: Optional[dict] = None,
    ttl_seconds: Optional[int] = None,
) -> str:
    """Save training state with loop metadata.

    Parameters
    ----------
    training_client:
        Active Tinker ``TrainingClient``.
    name:
        Human-readable label (e.g. ``"epoch-5"`` or ``"final"``).
    log_path:
        Local directory where a ``checkpoints.json`` manifest is maintained.
    kind:
        ``"state"`` (weights + optimiser) or ``"weights"`` (weights only).
        Currently only ``"state"`` is implemented.
    loop_state:
        Arbitrary dict persisted alongside the checkpoint (e.g.
        ``{"epoch": 5}``).  Used by ``get_last_checkpoint`` for resume.
    ttl_seconds:
        Optional TTL forwarded to Tinker's ``save_state``.

    Returns
    -------
    A ``tinker://`` path string identifying the checkpoint.
    """
    save_kwargs: dict = {"name": name}
    if ttl_seconds is not None:
        save_kwargs["ttl_seconds"] = ttl_seconds

    state_path: str = training_client.save_state(**save_kwargs).result().path
    print(f"[checkpoint] State saved: {state_path}")

    # Persist a local manifest so we can resume without querying Tinker.
    manifest_path = Path(log_path) / "checkpoints.json"
    manifest_path.parent.mkdir(parents=True, exist_ok=True)

    manifest = _read_manifest(manifest_path)
    entry = {
        "name": name,
        "state_path": state_path,
        "kind": kind,
        **(loop_state or {}),
    }
    manifest.append(entry)
    _write_manifest(manifest_path, manifest)

    return state_path


# ---------------------------------------------------------------------------
# Resume
# ---------------------------------------------------------------------------


def get_last_checkpoint(log_path: str) -> Optional[CheckpointInfo]:
    """Return the most recent checkpoint from the local manifest.

    Returns ``None`` if no checkpoints have been saved yet.
    """
    manifest = _read_manifest(Path(log_path) / "checkpoints.json")
    return _checkpoint_info(manifest[-1]) if manifest else None


def get_checkpoint(log_path: str, state_path: str) -> CheckpointInfo:
    """Return the checkpoint saved at ``state_path``.

    A checkpoint of another run is not in the local manifest; its epoch is 0.
    """
    for entry in reversed(_read_manifest(Path(log_path) / "checkpoints.json")):
        if entry["state_path"] == state_path:
            return _checkpoint_info(entry)
    return CheckpointInfo(state_path=state_path, epoch=0)


def _checkpoint_info(entry: dict) -> CheckpointInfo:
    return CheckpointInfo(state_path=entry["state_path"], epoch=entry.get("epoch", 0))
