"""Offline unit tests for pinned revision and SHA-256 verification in som.detection."""

import atexit
import hashlib
import hmac
import os
import re
import shutil
import socket
import tempfile
from pathlib import Path
from unittest.mock import MagicMock

import pytest
import torch
from PIL import Image

# Keep ultralytics and huggingface_hub strictly offline before importing som.
os.environ.setdefault("HF_HUB_OFFLINE", "1")
os.environ.setdefault("HF_HUB_DISABLE_TELEMETRY", "1")
os.environ.setdefault("YOLO_OFFLINE", "true")
os.environ.setdefault("YOLO_VERBOSE", "false")
if "YOLO_CONFIG_DIR" not in os.environ:
    _yolo_config_dir = tempfile.mkdtemp(prefix="som-test-yolo-")
    os.environ["YOLO_CONFIG_DIR"] = _yolo_config_dir
    atexit.register(shutil.rmtree, _yolo_config_dir, True)

from som import detection  # noqa: E402
from som.detection import (  # noqa: E402
    OMNIPARSER_MODEL_FILENAME,
    OMNIPARSER_MODEL_REVISION,
    OMNIPARSER_MODEL_SHA256,
    OMNIPARSER_REPO_ID,
    DetectionProcessor,
    _copy_verified_model,
)

VALID_PAYLOAD = b"verified-omniparser-v2-weights-payload"
VALID_SHA256 = hashlib.sha256(VALID_PAYLOAD).hexdigest()
TAMPERED_PAYLOAD = b"tampered-omniparser-v2-weights-payload"


def _pinned_snapshot_path(cache_dir: Path) -> Path:
    return (
        cache_dir
        / "models--microsoft--OmniParser-v2.0"
        / "snapshots"
        / OMNIPARSER_MODEL_REVISION
        / "icon_detect"
        / "model.pt"
    )


@pytest.fixture(autouse=True)
def _isolate_env_and_block_network(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """Prevent any test from reaching the network or reading repo-local weights."""
    monkeypatch.setattr(detection, "DEFAULT_MODEL_PATH", tmp_path / "default-weights" / "model.pt")
    monkeypatch.setenv("HF_HUB_OFFLINE", "1")
    monkeypatch.setenv("YOLO_OFFLINE", "true")

    def _no_network(*args: object, **kwargs: object) -> object:
        raise AssertionError(f"Unexpected network connection attempt: {args!r} {kwargs!r}")

    monkeypatch.setattr(socket, "create_connection", _no_network)


def test_pinned_constants_are_full_hex_digests() -> None:
    assert re.fullmatch(r"[0-9a-f]{40}", OMNIPARSER_MODEL_REVISION) is not None
    assert re.fullmatch(r"[0-9a-f]{64}", OMNIPARSER_MODEL_SHA256) is not None


def test_download_passes_pinned_revision_and_loads_matching_sha256(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    cache_dir = tmp_path / "hf-cache"
    downloaded = tmp_path / "downloaded" / "model.pt"
    downloaded.parent.mkdir(parents=True)
    downloaded.write_bytes(VALID_PAYLOAD)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_download = MagicMock(return_value=str(downloaded))
    mock_model = MagicMock(name="yolo-instance")
    mock_yolo = MagicMock(return_value=mock_model)
    compare_spy = MagicMock(wraps=hmac.compare_digest)
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)
    monkeypatch.setattr(detection.hmac, "compare_digest", compare_spy)

    processor = DetectionProcessor(cache_dir=cache_dir, force_device="cpu")
    processor.load_model()

    mock_download.assert_called_once_with(
        repo_id=OMNIPARSER_REPO_ID,
        filename=OMNIPARSER_MODEL_FILENAME,
        revision=OMNIPARSER_MODEL_REVISION,
        cache_dir=cache_dir,
    )
    compare_spy.assert_called_once_with(VALID_SHA256, VALID_SHA256)
    mock_yolo.assert_called_once_with(str(downloaded))
    assert processor.model is mock_model
    assert processor.model_path == downloaded
    assert not detection.DEFAULT_MODEL_PATH.exists()


def test_download_to_missing_explicit_model_path_copies_atomically(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    cache_dir = tmp_path / "hf-cache"
    downloaded = tmp_path / "downloaded" / "model.pt"
    downloaded.parent.mkdir(parents=True)
    downloaded.write_bytes(VALID_PAYLOAD)
    dest = tmp_path / "out" / "model.pt"

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    monkeypatch.setattr(detection, "hf_hub_download", MagicMock(return_value=str(downloaded)))
    mock_yolo = MagicMock(return_value=MagicMock(name="yolo-instance"))
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(model_path=dest, cache_dir=cache_dir, force_device="cpu")
    processor.load_model()

    assert dest.read_bytes() == VALID_PAYLOAD
    assert list(dest.parent.iterdir()) == [dest]
    mock_yolo.assert_called_once_with(str(dest))


def test_download_tampered_sha256_raises_before_yolo_and_does_not_copy(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    cache_dir = tmp_path / "hf-cache"
    downloaded = tmp_path / "downloaded" / "model.pt"
    downloaded.parent.mkdir(parents=True)
    downloaded.write_bytes(TAMPERED_PAYLOAD)
    dest = tmp_path / "out" / "model.pt"

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    monkeypatch.setattr(detection, "hf_hub_download", MagicMock(return_value=str(downloaded)))
    mock_yolo = MagicMock()
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(model_path=dest, cache_dir=cache_dir, force_device="cpu")
    with pytest.raises(ValueError, match="SHA-256 mismatch"):
        processor.load_model()

    mock_yolo.assert_not_called()
    assert processor.model is None
    assert not dest.exists()
    assert not dest.parent.exists()


def test_existing_model_path_accepts_matching_sha256_without_download(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    model_file = tmp_path / "model.pt"
    model_file.write_bytes(VALID_PAYLOAD)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256.upper())
    mock_download = MagicMock()
    mock_yolo = MagicMock(return_value=MagicMock(name="yolo-instance"))
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(model_path=model_file, force_device="cpu")
    processor.load_model()

    mock_download.assert_not_called()
    mock_yolo.assert_called_once_with(str(model_file))


def test_existing_model_path_rejects_tampered_sha256_before_yolo(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    model_file = tmp_path / "model.pt"
    model_file.write_bytes(TAMPERED_PAYLOAD)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_download = MagicMock()
    mock_yolo = MagicMock()
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(model_path=model_file, force_device="cpu")
    with pytest.raises(ValueError, match="SHA-256 mismatch"):
        processor.load_model()

    mock_download.assert_not_called()
    mock_yolo.assert_not_called()
    assert processor.model is None


def test_existing_default_model_path_rejects_tampered_sha256_before_yolo(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    detection.DEFAULT_MODEL_PATH.parent.mkdir(parents=True, exist_ok=True)
    detection.DEFAULT_MODEL_PATH.write_bytes(TAMPERED_PAYLOAD)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_download = MagicMock()
    mock_yolo = MagicMock()
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(force_device="cpu")
    with pytest.raises(ValueError, match="SHA-256 mismatch"):
        processor.load_model()

    mock_download.assert_not_called()
    mock_yolo.assert_not_called()
    assert processor.model is None
    assert processor.model_path is None


def test_pinned_cache_symlink_loads_offline_and_preserves_pt_suffix(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    cache_dir = tmp_path / "hf-cache"
    blob_path = cache_dir / "models--microsoft--OmniParser-v2.0" / "blobs" / VALID_SHA256
    blob_path.parent.mkdir(parents=True)
    blob_path.write_bytes(VALID_PAYLOAD)

    snapshot_path = _pinned_snapshot_path(cache_dir)
    snapshot_path.parent.mkdir(parents=True)
    os.symlink(os.path.join("..", "..", "..", "blobs", VALID_SHA256), snapshot_path)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_download = MagicMock()
    mock_yolo = MagicMock(return_value=MagicMock(name="yolo-instance"))
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(cache_dir=cache_dir, force_device="cpu")
    processor.load_model()

    mock_download.assert_not_called()
    mock_yolo.assert_called_once_with(str(snapshot_path))
    assert str(processor.model_path).endswith(".pt")


def test_pinned_cache_tampered_fails_closed_before_yolo(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    cache_dir = tmp_path / "hf-cache"
    snapshot_path = _pinned_snapshot_path(cache_dir)
    snapshot_path.parent.mkdir(parents=True)
    snapshot_path.write_bytes(TAMPERED_PAYLOAD)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_download = MagicMock()
    mock_yolo = MagicMock()
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(cache_dir=cache_dir, force_device="cpu")
    with pytest.raises(ValueError, match="SHA-256 mismatch"):
        processor.load_model()

    mock_download.assert_not_called()
    mock_yolo.assert_not_called()
    assert processor.model is None


def test_pinned_cache_symlink_escaping_cache_dir_is_rejected(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    outside = tmp_path / "outside.pt"
    outside.write_bytes(VALID_PAYLOAD)

    cache_dir = tmp_path / "hf-cache"
    snapshot_path = _pinned_snapshot_path(cache_dir)
    snapshot_path.parent.mkdir(parents=True)
    os.symlink(outside, snapshot_path)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_download = MagicMock()
    mock_yolo = MagicMock()
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(cache_dir=cache_dir, force_device="cpu")
    with pytest.raises(ValueError, match="escapes cache_dir"):
        processor.load_model()

    mock_download.assert_not_called()
    mock_yolo.assert_not_called()


def test_rogue_model_pt_elsewhere_in_cache_is_ignored(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    cache_dir = tmp_path / "hf-cache"
    rogue_paths = [
        cache_dir / "model.pt",
        cache_dir / "nested" / "model.pt",
        (
            cache_dir
            / "models--microsoft--OmniParser-v2.0"
            / "snapshots"
            / ("0" * 40)
            / "icon_detect"
            / "model.pt"
        ),
        (
            cache_dir
            / "models--other--repo"
            / "snapshots"
            / OMNIPARSER_MODEL_REVISION
            / "icon_detect"
            / "model.pt"
        ),
    ]
    for index, rogue in enumerate(rogue_paths):
        rogue.parent.mkdir(parents=True, exist_ok=True)
        # Mix matching and tampered payloads to prove lookup itself ignores rogue paths.
        rogue.write_bytes(VALID_PAYLOAD if index % 2 == 0 else TAMPERED_PAYLOAD)

    downloaded = tmp_path / "downloaded" / "model.pt"
    downloaded.parent.mkdir(parents=True)
    downloaded.write_bytes(VALID_PAYLOAD)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_download = MagicMock(return_value=str(downloaded))
    mock_yolo = MagicMock(return_value=MagicMock(name="yolo-instance"))
    monkeypatch.setattr(detection, "hf_hub_download", mock_download)
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(cache_dir=cache_dir, force_device="cpu")
    processor.load_model()

    mock_download.assert_called_once_with(
        repo_id=OMNIPARSER_REPO_ID,
        filename=OMNIPARSER_MODEL_FILENAME,
        revision=OMNIPARSER_MODEL_REVISION,
        cache_dir=cache_dir,
    )
    mock_yolo.assert_called_once_with(str(downloaded))


def test_directory_and_fifo_model_paths_are_rejected(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_yolo = MagicMock()
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    dir_path = tmp_path / "model.pt"
    dir_path.mkdir()
    with pytest.raises(ValueError, match="not a regular file"):
        DetectionProcessor(model_path=dir_path, force_device="cpu").load_model()

    if hasattr(os, "mkfifo"):
        fifo_path = tmp_path / "fifo_model.pt"
        os.mkfifo(fifo_path)
        with pytest.raises(ValueError, match="not a regular file"):
            DetectionProcessor(model_path=fifo_path, force_device="cpu").load_model()

    mock_yolo.assert_not_called()


def test_chunked_hashing_and_copy_toctou_cleanup(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.setattr(detection, "_HASH_CHUNK_SIZE", 4)
    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_yolo = MagicMock(return_value=MagicMock(name="yolo-instance"))
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    good = tmp_path / "good.pt"
    good.write_bytes(VALID_PAYLOAD)
    DetectionProcessor(model_path=good, force_device="cpu").load_model()
    mock_yolo.assert_called_once_with(str(good))

    flipped_last_byte = tmp_path / "flipped.pt"
    flipped_last_byte.write_bytes(VALID_PAYLOAD[:-1] + bytes([VALID_PAYLOAD[-1] ^ 0x01]))
    with pytest.raises(ValueError, match="SHA-256 mismatch"):
        DetectionProcessor(model_path=flipped_last_byte, force_device="cpu").load_model()
    assert mock_yolo.call_count == 1

    src = tmp_path / "swap.pt"
    src.write_bytes(VALID_PAYLOAD)
    dst = tmp_path / "copied" / "model.pt"

    def _mutate_during_precheck(path: Path, expected: str) -> None:
        assert path == src
        assert expected == VALID_SHA256
        src.write_bytes(TAMPERED_PAYLOAD)

    monkeypatch.setattr(detection, "_verify_model_sha256", _mutate_during_precheck)
    with pytest.raises(ValueError, match="SHA-256 mismatch while copying"):
        _copy_verified_model(src, dst, VALID_SHA256)

    assert not dst.exists()
    assert list(dst.parent.iterdir()) == []


def test_download_error_raises_runtime_error_without_calling_yolo(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.setattr(detection, "hf_hub_download", MagicMock(side_effect=OSError("offline")))
    mock_yolo = MagicMock()
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(cache_dir=tmp_path / "cache", force_device="cpu")
    with pytest.raises(RuntimeError, match="Failed to download model"):
        processor.load_model()

    mock_yolo.assert_not_called()
    assert processor.model is None


def test_load_model_skips_reload_when_already_loaded(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    model_file = tmp_path / "model.pt"
    model_file.write_bytes(VALID_PAYLOAD)

    monkeypatch.setattr(detection, "OMNIPARSER_MODEL_SHA256", VALID_SHA256)
    mock_yolo = MagicMock(return_value=MagicMock(name="yolo-instance"))
    monkeypatch.setattr(detection, "YOLO", mock_yolo)

    processor = DetectionProcessor(model_path=model_file, force_device="cpu")
    processor.load_model()
    processor.load_model()

    mock_yolo.assert_called_once_with(str(model_file))


def _processor_with_model(predict: object, device: str) -> DetectionProcessor:
    processor = DetectionProcessor(force_device=device)
    processor.model = MagicMock(name="yolo-instance")
    processor.model.predict.side_effect = predict
    return processor


@pytest.mark.parametrize(("device", "scales"), [("cpu", 1), ("cuda", 3)])
def test_detection_that_fails_at_every_scale_raises(device: str, scales: int) -> None:
    error = RuntimeError("out of memory")
    processor = _processor_with_model(error, device)

    with pytest.raises(RuntimeError, match="failed at every scale: out of memory") as raised:
        processor.detect_icons(Image.new("RGB", (100, 100)))

    assert raised.value.__cause__ is error
    assert processor.model.predict.call_count == scales


def test_detection_keeps_the_results_of_the_scales_that_work() -> None:
    result = MagicMock()
    result.boxes.conf = torch.tensor([0.9])
    result.boxes.xyxy = torch.tensor([[10.0, 20.0, 30.0, 40.0]])

    def predict(*, imgsz: int, **_kwargs: object) -> list:
        if imgsz == 1920:
            raise RuntimeError("out of memory")
        return [result]

    (found,) = _processor_with_model(predict, "cuda").detect_icons(Image.new("RGB", (100, 100)))
    assert found["bbox"] == pytest.approx([0.1, 0.2, 0.3, 0.4])


def test_a_screen_without_icons_gives_an_empty_list() -> None:
    processor = _processor_with_model(lambda **_kwargs: [], "cpu")
    assert processor.detect_icons(Image.new("RGB", (100, 100))) == []


def test_a_box_that_is_not_a_place_on_the_screen_is_dropped() -> None:
    nan = float("nan")
    result = MagicMock()
    result.boxes.conf = torch.tensor([0.9, 0.9, nan, 0.9, 0.8])
    result.boxes.xyxy = torch.tensor(
        [
            [nan, 20.0, 30.0, 40.0],
            [120.0, 20.0, 130.0, 40.0],  # right of the image
            [60.0, 60.0, 70.0, 70.0],
            [30.0, 20.0, 10.0, 40.0],  # corners swapped
            [-10.0, 20.0, 30.0, 110.0],
        ]
    )
    processor = _processor_with_model(lambda **_kwargs: [result], "cpu")
    (found,) = processor.detect_icons(Image.new("RGB", (100, 100)))
    assert found["bbox"] == pytest.approx([0.0, 0.2, 0.3, 1.0])
