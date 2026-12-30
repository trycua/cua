"""Offline tests for som.detect.check_ocr_box: TLS checks stay on and results are unchanged."""

import atexit
import os
import shutil
import ssl
import tempfile
from pathlib import Path

import numpy as np
import pytest
from PIL import Image

# Keep ultralytics and huggingface_hub strictly offline before importing som.
os.environ.setdefault("HF_HUB_OFFLINE", "1")
os.environ.setdefault("YOLO_OFFLINE", "true")
if "YOLO_CONFIG_DIR" not in os.environ:
    _yolo_config_dir = tempfile.mkdtemp(prefix="som-test-yolo-")
    os.environ["YOLO_CONFIG_DIR"] = _yolo_config_dir
    atexit.register(shutil.rmtree, _yolo_config_dir, True)

import easyocr  # noqa: E402
from som import detect  # noqa: E402
from som.detect import check_ocr_box  # noqa: E402
from som.ocr import OCRProcessor  # noqa: E402

FACTORY = ssl._create_default_https_context
RESULTS = [
    ([[10, 5], [30, 5], [30, 15], [10, 15]], "Save", 0.9),
    ([[1, 1], [2, 1], [2, 2], [1, 2]], "exactly at the threshold", 0.5),
    ([[1, 1], [2, 1], [2, 2], [1, 2]], "unsure", 0.2),
]


def _assert_tls_is_verified() -> None:
    assert ssl._create_default_https_context is FACTORY
    context = ssl._create_default_https_context()
    assert context.verify_mode == ssl.CERT_REQUIRED
    assert context.check_hostname


class FakeReader:
    """Checks the TLS settings when EasyOCR would download and when it reads."""

    calls: list = []
    load_error: Exception | None = None
    read_error: Exception | None = None

    def __init__(self, *_args: object, **_kwargs: object) -> None:
        self.calls.append("load")
        _assert_tls_is_verified()
        if self.load_error:
            raise self.load_error

    def readtext(self, image: np.ndarray, **_kwargs: object) -> list:
        self.calls.append(image)
        _assert_tls_is_verified()
        if self.read_error:
            raise self.read_error
        return RESULTS


@pytest.fixture
def reader(monkeypatch: pytest.MonkeyPatch) -> type[FakeReader]:
    fake = type("Reader", (FakeReader,), {"calls": []})
    monkeypatch.setattr(easyocr, "Reader", fake)
    monkeypatch.setattr(OCRProcessor, "_shared_reader", None)
    return fake


@pytest.fixture
def image_path(tmp_path: Path) -> Path:
    path = tmp_path / "screen.png"
    Image.new("RGB", (70, 30), (255, 0, 0)).save(path)
    return path


def test_text_and_pixel_boxes(reader: type[FakeReader], image_path: Path) -> None:
    for path in (image_path, str(image_path)):
        texts, boxes = check_ocr_box(path)
        assert texts == ["Save"]
        assert len(boxes) == 1
        assert boxes[0] == pytest.approx([10, 5, 30, 15])
    load, first, _second = reader.calls  # the reader is loaded once
    assert load == "load"
    assert first.shape == (30, 70, 3)
    assert first[0, 0].tolist() == [0, 0, 255]  # BGR, as OpenCV reads it
    _assert_tls_is_verified()


@pytest.mark.parametrize("stage", ["load_error", "read_error"])
def test_a_failure_gives_no_results_and_keeps_tls_checks(
    reader: type[FakeReader], image_path: Path, stage: str
) -> None:
    error = ssl.SSLCertVerificationError("certificate verify failed")
    setattr(reader, stage, error)
    assert check_ocr_box(image_path) == ([], [])
    assert "load" in reader.calls
    _assert_tls_is_verified()


def test_an_unreadable_image_gives_no_results(reader: type[FakeReader], tmp_path: Path) -> None:
    assert check_ocr_box(tmp_path / "missing.png") == ([], [])
    assert reader.calls == []


def test_the_package_never_disables_tls_checks() -> None:
    import som

    for module in Path(som.__file__).parent.rglob("*.py"):
        source = module.read_text(encoding="utf-8")
        for word in ("_create_unverified_context", "_create_default_https_context", "CERT_NONE"):
            assert word not in source, (module.name, word)


def test_a_box_of_four_numbers_is_x_y_width_height(reader: type[FakeReader]) -> None:
    from som.util.utils import get_xywh, get_xyxy

    for box in ([10, 20, 30, 40], [100, 200, 30, 40]):
        x, y, width, height = box
        assert tuple(get_xywh(box)) == (x, y, width, height)
        assert get_xyxy(box) == (x, y, x + width, y + height)


@pytest.mark.parametrize(
    "arguments, use_ocr", [([], True), (["--ocr"], True), (["--no-ocr"], False)]
)
def test_the_command_can_run_without_ocr(
    monkeypatch: pytest.MonkeyPatch, image_path: Path, arguments: list, use_ocr: bool
) -> None:
    used = []

    class Parser:
        def __init__(self, **_kwargs: object) -> None:
            pass

        def process_image(self, image: Image.Image, use_ocr: bool, **_kwargs: object) -> tuple:
            used.append(use_ocr)
            return image, []

    monkeypatch.setattr(detect, "OmniParser", Parser)
    monkeypatch.setattr("sys.argv", ["som", str(image_path), *arguments])
    assert detect.main() == 0
    assert used == [use_ocr]


def test_an_unknown_box_format_is_refused_before_the_ocr(monkeypatch: pytest.MonkeyPatch) -> None:
    from som.util import utils

    reads = []

    class Reader:
        def readtext(self, *_args: object, **_kwargs: object) -> list:
            reads.append(1)
            return []

    monkeypatch.setattr(utils, "reader", Reader(), raising=False)
    with pytest.raises(ValueError, match="output_bb_format"):
        utils.check_ocr_box(Image.new("RGB", (8, 8)), display_img=False, output_bb_format="xyhw")
    assert reads == []
