import hashlib
import hmac
import logging
import math
import os
import stat
import tempfile
from pathlib import Path
from typing import Any, BinaryIO, Dict, List, Optional, Tuple

import numpy as np
import torch
import torchvision
from huggingface_hub import hf_hub_download
from PIL import Image
from ultralytics import YOLO

from .models import clip_box

logger = logging.getLogger(__name__)

OMNIPARSER_REPO_ID = "microsoft/OmniParser-v2.0"
OMNIPARSER_MODEL_FILENAME = "icon_detect/model.pt"
OMNIPARSER_MODEL_REVISION = "f55d0750e5b94db2125ef0b45b0fa4a85ddc59b4"
OMNIPARSER_MODEL_SHA256 = "dab3d4351ad00b035db829909a4db98354d5a90f6990e4ac00222a9a95d4bf57"
DEFAULT_MODEL_PATH = Path(__file__).parent / "weights" / "icon_detect" / "model.pt"
_HASH_CHUNK_SIZE = 1024 * 1024


def _expected_cached_model_path(cache_dir: Path) -> Path:
    """Return the exact Hugging Face snapshot path for the pinned OmniParser weights."""
    repo_dir = f"models--{OMNIPARSER_REPO_ID.replace('/', '--')}"
    return (
        cache_dir
        / repo_dir
        / "snapshots"
        / OMNIPARSER_MODEL_REVISION
        / Path(*OMNIPARSER_MODEL_FILENAME.split("/"))
    )


def _open_regular_file(path: Path) -> BinaryIO:
    """Open path for binary reading, rejecting non-regular files without blocking on FIFOs."""
    if path.is_dir():
        raise ValueError(f"Model path is not a regular file: {path}")
    flags = os.O_RDONLY
    if hasattr(os, "O_BINARY"):
        flags |= os.O_BINARY
    if hasattr(os, "O_NONBLOCK"):
        flags |= os.O_NONBLOCK
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f"Model path is not a regular file: {path}")
    except BaseException:
        os.close(fd)
        raise
    return os.fdopen(fd, "rb")


def _verify_model_sha256(path: Path, expected_sha256: str) -> None:
    """Verify that path is a regular file whose SHA-256 matches expected_sha256."""
    expected = expected_sha256.lower()
    digest = hashlib.sha256()
    with _open_regular_file(path) as handle:
        for chunk in iter(lambda: handle.read(_HASH_CHUNK_SIZE), b""):
            digest.update(chunk)
    actual = digest.hexdigest().lower()
    if not hmac.compare_digest(actual, expected):
        raise ValueError(f"Model SHA-256 mismatch for {path}: expected {expected}, got {actual}")


def _copy_verified_model(src: Path, dst: Path, expected_sha256: str) -> None:
    """Verify src against expected_sha256 and atomically copy it to dst."""
    expected = expected_sha256.lower()
    if dst.exists() and os.path.samefile(src, dst):
        _verify_model_sha256(dst, expected)
        return

    # Verify before creating destination directories or temp files for tampered weights.
    _verify_model_sha256(src, expected)
    dst.parent.mkdir(parents=True, exist_ok=True)

    digest = hashlib.sha256()
    tmp_path: Optional[Path] = None
    try:
        with (
            _open_regular_file(src) as reader,
            tempfile.NamedTemporaryFile(
                mode="wb",
                dir=dst.parent,
                prefix=f".{dst.name}.",
                suffix=".tmp",
                delete=False,
            ) as writer,
        ):
            tmp_path = Path(writer.name)
            for chunk in iter(lambda: reader.read(_HASH_CHUNK_SIZE), b""):
                digest.update(chunk)
                writer.write(chunk)
            writer.flush()
            os.fsync(writer.fileno())

        actual = digest.hexdigest().lower()
        if not hmac.compare_digest(actual, expected):
            raise ValueError(
                f"Model SHA-256 mismatch while copying {src}: expected {expected}, got {actual}"
            )
        os.replace(tmp_path, dst)
        tmp_path = None
    finally:
        if tmp_path is not None:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass


class DetectionProcessor:
    """Class for handling YOLO-based icon detection."""

    def __init__(
        self,
        model_path: Optional[Path] = None,
        cache_dir: Optional[Path] = None,
        force_device: Optional[str] = None,
    ):
        """Initialize the detection processor.

        Args:
            model_path: Path to YOLOv8 model
            cache_dir: Directory to cache downloaded models
            force_device: Force specific device (cuda, cpu, mps)
        """
        self.model_path = Path(model_path) if model_path is not None else None
        self.cache_dir = Path(cache_dir) if cache_dir is not None else None
        self.model = None  # type: Any  # Will be set to YOLO model in load_model

        # Set device
        self.device = "cpu"
        if torch.cuda.is_available() and force_device != "cpu":
            self.device = "cuda"
        elif (
            hasattr(torch, "backends")
            and hasattr(torch.backends, "mps")
            and torch.backends.mps.is_available()
            and force_device != "cpu"
        ):
            self.device = "mps"

        if force_device:
            self.device = force_device

        logger.info(f"Using device: {self.device}")

    def _resolve_cached_or_download_model(self) -> Path:
        """Return the exact pinned cached model path, or download the pinned revision."""
        if self.cache_dir is not None:
            expected_cache_path = _expected_cached_model_path(self.cache_dir)
            if expected_cache_path.exists():
                cache_root = self.cache_dir.resolve(strict=True)
                resolved_cache_path = expected_cache_path.resolve(strict=True)
                if not resolved_cache_path.is_relative_to(cache_root):
                    raise ValueError(f"Cached model path escapes cache_dir: {expected_cache_path}")
                logger.info(f"Found pinned model in cache: {expected_cache_path}")
                return expected_cache_path

        logger.info(
            "Model not found locally, downloading pinned Microsoft OmniParser-v2.0 "
            f"({OMNIPARSER_MODEL_REVISION[:12]})..."
        )
        try:
            downloaded_path = hf_hub_download(
                repo_id=OMNIPARSER_REPO_ID,
                filename=OMNIPARSER_MODEL_FILENAME,
                revision=OMNIPARSER_MODEL_REVISION,
                cache_dir=self.cache_dir,
            )
        except Exception as e:
            raise FileNotFoundError(
                f"Failed to download model: {str(e)}\n"
                "Please ensure you have internet connection and huggingface-hub installed."
            ) from e

        if not isinstance(downloaded_path, (str, os.PathLike)):
            raise ValueError(f"Unexpected path returned by hf_hub_download: {downloaded_path!r}")
        logger.info(f"Model downloaded to cache: {downloaded_path}")
        return Path(downloaded_path)

    def load_model(self) -> None:
        """Load or download the pinned, SHA-256-verified YOLO model."""
        try:
            if self.model is not None:
                logger.info("Model already loaded, skipping reload")
                return

            if self.model_path is None:
                if DEFAULT_MODEL_PATH.exists():
                    target_path = DEFAULT_MODEL_PATH
                else:
                    target_path = self._resolve_cached_or_download_model()
                _verify_model_sha256(target_path, OMNIPARSER_MODEL_SHA256)
            elif self.model_path.exists():
                target_path = self.model_path
                _verify_model_sha256(target_path, OMNIPARSER_MODEL_SHA256)
            else:
                source_path = self._resolve_cached_or_download_model()
                _copy_verified_model(source_path, self.model_path, OMNIPARSER_MODEL_SHA256)
                target_path = self.model_path
                logger.info(f"Verified model copied to: {target_path}")

            logger.info(f"Loading YOLOv8 model from {target_path}")
            model = YOLO(str(target_path))  # Convert Path to string for compatibility

            if model is None:
                raise ValueError("Model failed to initialize but didn't raise an exception")

            if self.device in ["cuda", "mps"]:
                model.to(self.device)

            self.model_path = target_path
            self.model = model
            logger.info(f"Model loaded successfully with device: {self.device}")
        except ValueError as e:
            logger.error(f"Failed to load model: {str(e)}")
            self.model = None
            raise
        except Exception as e:
            logger.error(f"Failed to load model: {str(e)}")
            # Re-raise with more informative message but preserve the model as None
            self.model = None
            raise RuntimeError(f"Failed to initialize detection model: {str(e)}") from e

    def detect_icons(
        self,
        image: Image.Image,
        box_threshold: float = 0.05,
        iou_threshold: float = 0.1,
        multi_scale: bool = True,
    ) -> List[Dict[str, Any]]:
        """Detect icons in an image using YOLO.

        Args:
            image: PIL Image to process
            box_threshold: Confidence threshold for detection
            iou_threshold: IOU threshold for NMS
            multi_scale: Whether to use multi-scale detection

        Returns:
            List of icon detection dictionaries

        Raises:
            RuntimeError: If detection failed at every scale
        """
        # Load model if not already loaded
        if self.model is None:
            self.load_model()

        # Double-check the model was successfully loaded
        if self.model is None:
            logger.error("Model failed to load and is still None")
            return []  # Return empty list instead of crashing

        img_width, img_height = image.size
        all_detections = []

        # Define detection scales
        scales = (
            [{"size": 1280, "conf": box_threshold}]  # Single scale for CPU
            if self.device == "cpu"
            else [
                {"size": 640, "conf": box_threshold},  # Base scale
                {"size": 1280, "conf": box_threshold},  # Medium scale
                {"size": 1920, "conf": box_threshold},  # Large scale
            ]
        )

        if not multi_scale:
            scales = [scales[0]]

        # Run detection at each scale
        last_error: Optional[Exception] = None
        failed_scales = 0
        for scale in scales:
            try:
                if self.model is None:
                    logger.error("Model is None, skipping detection")
                    continue

                results = self.model.predict(
                    source=image,
                    conf=scale["conf"],
                    iou=iou_threshold,
                    max_det=1000,
                    verbose=False,
                    augment=self.device != "cpu",
                    agnostic_nms=True,
                    imgsz=scale["size"],
                    device=self.device,
                )

                # Process results
                for r in results:
                    boxes = r.boxes
                    if not hasattr(boxes, "conf") or not hasattr(boxes, "xyxy"):
                        logger.warning("Boxes object missing expected attributes")
                        continue

                    confidences = boxes.conf
                    coords = boxes.xyxy

                    # Handle different types of tensors (PyTorch, NumPy, etc.)
                    if hasattr(confidences, "cpu"):
                        confidences = confidences.cpu()
                    if hasattr(coords, "cpu"):
                        coords = coords.cpu()

                    for conf, bbox in zip(confidences, coords):
                        # Normalize coordinates
                        box = clip_box(*bbox.tolist(), img_width, img_height)
                        if box is None or not math.isfinite(conf.item()):
                            continue
                        x1, y1, x2, y2 = box
                        norm_bbox = [
                            x1 / img_width,
                            y1 / img_height,
                            x2 / img_width,
                            y2 / img_height,
                        ]

                        all_detections.append(
                            {
                                "type": "icon",
                                "confidence": conf.item(),
                                "bbox": norm_bbox,
                                "scale": scale["size"],
                                "interactivity": True,
                            }
                        )

            except Exception as e:
                logger.warning(f"Detection failed at scale {scale['size']}: {str(e)}")
                last_error = e
                failed_scales += 1
                continue

        # An empty list means that the screen has no icons, not that nothing looked.
        if failed_scales == len(scales):
            raise RuntimeError(
                f"Icon detection failed at every scale: {last_error}"
            ) from last_error

        # Merge detections using NMS
        if len(all_detections) > 0:
            boxes = torch.tensor([d["bbox"] for d in all_detections])
            scores = torch.tensor([d["confidence"] for d in all_detections])

            keep_indices = torchvision.ops.nms(boxes, scores, iou_threshold)

            merged_detections = [all_detections[i] for i in keep_indices]
        else:
            merged_detections = []

        return merged_detections
