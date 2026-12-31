from __future__ import annotations

import json
import os
import uuid
from dataclasses import asdict, is_dataclass
from datetime import datetime
from io import BytesIO
from pathlib import Path
from typing import Any, Dict, List, Optional

from datasets import Dataset, Features
from datasets import Image as HFImage
from datasets import Sequence, Value
from PIL import ExifTags, Image


def _jsonable(value: Any) -> Any:
    """A value JSON has no type for: a numpy scalar as its number, else its repr.

    Task code decides what an evaluation returns, and an event that cannot be
    recorded must not fail a task that has been graded.
    """
    return value.item() if getattr(value, "ndim", None) == 0 else repr(value)


def _dump(payload: Dict[str, Any]) -> str:
    """``payload`` as JSON; an entry JSON cannot hold (a dict with tuple keys, a
    structure that contains itself) as its repr."""
    # ASCII escapes: Arrow cannot store half a surrogate pair, which model
    # output can contain, and one such string would lose the whole trace.
    try:
        return json.dumps(payload, default=_jsonable)
    except (TypeError, ValueError):
        entries: Dict[str, Any] = {}
        for key, value in payload.items():
            try:
                entries[str(key)] = json.loads(json.dumps(value, default=_jsonable))
            except (TypeError, ValueError):
                entries[str(key)] = repr(value)
        return json.dumps(entries)


def _png(data: bytes | bytearray) -> bytes:
    """The image file ``data`` as PNG: a PNG screenshot unchanged, else converted.

    Compressing a screenshot again takes many times longer than decoding it.
    Raises for a file that does not decode, which would make the trace unreadable.
    """
    with Image.open(BytesIO(data)) as image:
        image.load()
        if (
            image.format == "PNG"
            and image.mode in ("RGB", "RGBA")
            and "transparency" not in image.info
            # ``datasets`` turns an image with an orientation when it reads it.
            and image.getexif().get(ExifTags.Base.Orientation) is None
        ):
            return bytes(data)
        out = BytesIO()
        image.convert("RGBA").save(out, format="PNG")
        return out.getvalue()


class Tracing:
    """Lightweight trajectory tracing using Hugging Face Datasets.

    Records events with arbitrary JSON metadata and a list of PIL images.
    Exposes a datasets.Dataset-compatible interface for saving/pushing.
    """

    def __init__(self, env: Any) -> None:
        self.env = env
        self._trajectory_id: Optional[str] = None
        self._rows: List[Dict[str, Any]] = []
        self._dataset: Optional[Dataset] = None

    # --- Lifecycle ---
    def start(self, trajectory_id: Optional[str] = None) -> str:
        """Start a new trajectory. Resets any previously recorded rows.

        Returns the trajectory_id used.
        """
        self._trajectory_id = trajectory_id or str(uuid.uuid4())
        self._rows = []
        self._dataset = None
        return self._trajectory_id

    @property
    def trajectory_id(self) -> Optional[str]:
        return self._trajectory_id

    # --- Recording ---
    def record(
        self,
        event_name: str,
        data_dict: Dict[str, Any],
        data_images: List[Image.Image | bytes] | None = None,
    ) -> None:
        if self._trajectory_id is None:
            # If tracing hasn't been started, ignore silently to avoid surprising callers
            return
        # Ensure JSON-serializable dict
        payload: Dict[str, Any]
        if is_dataclass(data_dict):  # type: ignore[arg-type]
            payload = asdict(data_dict)  # type: ignore[assignment]
        else:
            payload = dict(data_dict)
        # Serialize JSON as string; leave images as PIL for HF to ingest
        row = {
            "event_name": str(event_name),
            "data_json": _dump(payload),
            "data_images": list(data_images or []),
            "trajectory_id": str(self._trajectory_id),
            "timestamp": datetime.utcnow().isoformat(timespec="milliseconds") + "Z",
        }
        self._rows.append(row)
        # Invalidate cached dataset; it can be rebuilt lazily
        self._dataset = None

    # --- Accessors ---
    @property
    def dataset(self) -> Dataset:
        """Return a HF Dataset built from current rows, constructing lazily.

        Features schema:
          - event_name: str
          - data_json: dict (JSON-like)
          - data_images: Sequence(Image)
          - trajectory_id: str
          - timestamp: str
        """
        if self._dataset is None:
            feats = Features(
                {
                    "event_name": Value("string"),
                    "data_json": Value("string"),
                    "data_images": Sequence(HFImage()),
                    "trajectory_id": Value("string"),
                    "timestamp": Value("string"),
                }
            )

            # Convert inputs to a format compatible with HF Image feature
            def _row_adapter(r: Dict[str, Any]) -> Dict[str, Any]:
                imgs = r.get("data_images") or []
                adapted = []
                for img in imgs:
                    if isinstance(img, Image.Image):
                        adapted.append(img)
                    elif isinstance(img, (bytes, bytearray)):
                        adapted.append({"bytes": _png(img), "path": None})
                    else:
                        raise ValueError(f"Unsupported image type: {type(img)}")
                out = dict(r)
                out["data_images"] = adapted
                return out

            rows = [_row_adapter(r) for r in self._rows]
            self._dataset = Dataset.from_list(rows, features=feats)
        return self._dataset

    # --- Persistence ---
    def save_to_disk(
        self,
        output_dir: str,
        save_pngs: bool = False,
        image_dir: Optional[str] = None,
        filter_events: Optional[List[str]] = None,
    ) -> None:
        if save_pngs:
            self._save_to_disk_with_separate_pngs(output_dir, image_dir, filter_events)
        else:
            if len(self._rows) == 0:
                raise RuntimeError("No tracing data to save")
            dataset_to_save = self.dataset
            if filter_events:
                dataset_to_save = self._filter_dataset_by_events(self.dataset, filter_events)
            dataset_to_save.save_to_disk(output_dir)

    def _save_to_disk_with_separate_pngs(
        self,
        output_dir: str,
        image_dir: Optional[str] = None,
        filter_events: Optional[List[str]] = None,
    ) -> None:
        """Save dataset with PNG images extracted to separate files."""
        import hashlib

        output_path = Path(output_dir)
        imgs_dir = Path(image_dir) if image_dir else output_path / "imgs"
        imgs_dir.mkdir(parents=True, exist_ok=True)

        print(f"Saving tracing dataset to {output_dir} with images in {imgs_dir}")

        try:
            imgs_reference = Path(os.path.relpath(imgs_dir, output_path)).as_posix()
        except ValueError:
            # Windows cannot make relative paths between different drives.
            imgs_reference = imgs_dir.resolve().as_posix()

        # Filter rows by event_name if specified
        rows_to_process = self._rows
        if filter_events:
            rows_to_process = [row for row in self._rows if row.get("event_name") in filter_events]
            print(
                f"  Filtered to {len(rows_to_process)} rows with events: {', '.join(filter_events)}"
            )

        # Create modified dataset with image paths instead of PIL images
        modified_rows = []

        for row in rows_to_process:
            modified_row = dict(row)
            image_paths = []

            for img in row.get("data_images", []):
                if isinstance(img, Image.Image):
                    # Generate hash-based filename
                    img_bytes = BytesIO()
                    img.save(img_bytes, format="PNG")
                    img_data = img_bytes.getvalue()

                    # Create hash from image data
                    img_hash = hashlib.sha256(img_data).hexdigest()[:16]
                    img_filename = f"{img_hash}.png"
                    img_path = imgs_dir / img_filename

                    # Save PNG file
                    img_path.write_bytes(img_data)

                    # Store relative path
                    image_paths.append(f"{imgs_reference}/{img_filename}")
                elif isinstance(img, (bytes, bytearray)):
                    # Generate hash-based filename
                    img_hash = hashlib.sha256(img).hexdigest()[:16]
                    img_filename = f"{img_hash}.png"
                    img_path = imgs_dir / img_filename

                    # Save PNG file
                    img_path.write_bytes(_png(img))

                    # Store relative path
                    image_paths.append(f"{imgs_reference}/{img_filename}")

            # Replace data_images with file paths
            modified_row["data_images"] = image_paths
            modified_rows.append(modified_row)

        # Create new dataset with string paths instead of Image features
        from datasets import Features, Sequence, Value

        feats = Features(
            {
                "event_name": Value("string"),
                "data_json": Value("string"),
                "data_images": Sequence(Value("string")),  # Changed to string paths
                "trajectory_id": Value("string"),
                "timestamp": Value("string"),
            }
        )

        modified_dataset = Dataset.from_list(modified_rows, features=feats)
        modified_dataset.save_to_disk(str(output_path))

    def _filter_dataset_by_events(self, dataset: Dataset, filter_events: List[str]) -> Dataset:
        """Filter dataset to only include rows with specified event_name values."""
        filtered_indices = [
            i for i, name in enumerate(dataset["event_name"]) if name in filter_events
        ]
        filtered_dataset = dataset.select(filtered_indices)
        print(f"  Filtered to {len(filtered_dataset)} rows with events: {', '.join(filter_events)}")
        return filtered_dataset

    def push_to_hub(self, repo_id: str, private: bool | None = None) -> str:
        # Returns revision or commit hash
        return self.dataset.push_to_hub(repo_id=repo_id, private=bool(private))

    # --- Helpers ---
    @staticmethod
    def bytes_to_image(png_bytes: bytes) -> Image.Image:
        return Image.open(BytesIO(png_bytes)).convert("RGBA")
