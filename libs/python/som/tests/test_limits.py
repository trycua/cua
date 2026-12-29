"""Offline tests of the OCR time limit, the image size limit and serialized results."""

import atexit
import os
import shutil
import tempfile
import threading
import time
from pathlib import Path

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
from som import ocr as ocr_module  # noqa: E402
from som.models import (  # noqa: E402
    BoundingBox,
    ParseResult,
    ParserMetadata,
    TextElement,
)

RESULTS = [([[10, 5], [30, 5], [30, 15], [10, 15]], "Save", 0.9)]
IMAGE = Image.new("RGB", (70, 30))


class FakeReader:
    delay = 0.0

    def __init__(self, *_args: object, **_kwargs: object) -> None:
        pass

    def readtext(self, *_args: object, **_kwargs: object) -> list:
        time.sleep(self.delay)
        return RESULTS


@pytest.fixture
def reader(monkeypatch: pytest.MonkeyPatch) -> type[FakeReader]:
    fake = type("Reader", (FakeReader,), {})
    monkeypatch.setattr(easyocr, "Reader", fake)
    monkeypatch.setattr(ocr_module.OCRProcessor, "_shared_reader", None)
    return fake


def _in_thread(func):
    result = []
    thread = threading.Thread(target=lambda: result.append(func()))
    thread.start()
    thread.join(20)
    return result[0]


def _here(func):
    return func()


@pytest.mark.parametrize("call", [_here, _in_thread])
def test_ocr_stops_at_its_time_limit_in_every_thread(reader: type[FakeReader], call) -> None:
    processor = ocr_module.OCRProcessor()
    reader.delay = 3
    begin = time.monotonic()
    assert call(lambda: processor.detect_text(IMAGE, timeout_seconds=1)) == []
    assert time.monotonic() - begin < 2.5
    # The next call waits for the one that still runs, and then works.
    reader.delay = 0
    (found,) = call(lambda: processor.detect_text(IMAGE, timeout_seconds=10))
    assert found["content"] == "Save"


def test_ocr_works_without_sigalrm(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch
) -> None:
    import signal

    monkeypatch.delattr(signal, "SIGALRM")  # as on Windows
    (found,) = ocr_module.OCRProcessor().detect_text(IMAGE)
    assert found["content"] == "Save"


def test_no_time_limit(reader: type[FakeReader]) -> None:
    assert len(ocr_module.OCRProcessor().detect_text(IMAGE, timeout_seconds=0)) == 1


def test_an_error_of_the_reader_gives_no_results(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch
) -> None:
    def fail(*_args: object, **_kwargs: object) -> list:
        raise RuntimeError("out of memory")

    monkeypatch.setattr(reader, "readtext", fail)
    assert ocr_module.OCRProcessor().detect_text(IMAGE) == []
    monkeypatch.undo()


def test_the_ocr_helper_works_in_a_worker_thread(reader: type[FakeReader], monkeypatch) -> None:
    import importlib
    import sys

    monkeypatch.delitem(sys.modules, "som.util.utils", raising=False)
    utils = importlib.import_module("som.util.utils")  # loads a reader
    (texts, boxes), _ = _in_thread(lambda: utils.check_ocr_box(IMAGE, display_img=False))
    assert texts == ["Save"]
    assert boxes == [(10, 5, 20, 10)]


@pytest.fixture
def helper(reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch):
    import importlib
    import sys

    monkeypatch.delitem(sys.modules, "som.util.utils", raising=False)
    utils = importlib.import_module("som.util.utils")  # loads a reader
    monkeypatch.setattr(utils.plt, "imshow", lambda *_args: None)
    return utils


@pytest.mark.parametrize("display", [True, False])
def test_the_ocr_helper_returns_the_requested_box_format(helper, display: bool) -> None:
    for box_format, box in (("xywh", (10, 5, 20, 10)), ("xyxy", (10, 5, 30, 15))):
        (_, boxes), _ = helper.check_ocr_box(
            IMAGE, display_img=display, output_bb_format=box_format
        )
        assert boxes == [box]


@pytest.mark.parametrize("mode", ["RGBA", "L", "LA", "P", "1"])
def test_the_ocr_helper_reads_the_colours_of_every_image_mode(
    helper, monkeypatch: pytest.MonkeyPatch, mode: str
) -> None:
    seen = []
    monkeypatch.setattr(
        helper.reader, "readtext", lambda image, **_kwargs: seen.append(image) or RESULTS
    )
    image = Image.new("RGB", (70, 30), (255, 255, 255)).convert(mode)
    (texts, _), _ = helper.check_ocr_box(image)
    assert texts == ["Save"]
    assert seen[0].shape == (30, 70, 3) and seen[0].min() == 255


@pytest.mark.parametrize("mode", ["RGBA", "L", "LA", "P", "1"])
def test_every_image_mode_is_processed(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch, mode: str
) -> None:
    parser = detect.OmniParser()
    icon = {"bbox": [0.6, 0.6, 0.9, 0.9], "confidence": 0.9}
    seen = []
    monkeypatch.setattr(
        parser.detector, "detect_icons", lambda image, **_kwargs: seen.append(image.mode) or [icon]
    )
    annotated, elements = parser.process_image(IMAGE.convert(mode))
    assert annotated.mode == "RGB" and seen == ["RGB"]
    assert len(elements) == 2


def test_a_decompression_bomb_is_not_decoded(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    path = tmp_path / "bomb.png"
    IMAGE.save(path)
    monkeypatch.setattr(Image, "MAX_IMAGE_PIXELS", 100)
    decoded = []
    monkeypatch.setattr(detect.cv2, "imread", lambda *args: decoded.append(args))
    assert detect.check_ocr_box(path) == ([], [])
    assert decoded == []


def test_an_image_that_only_opencv_reads_is_not_decoded(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    # OpenCV finds the format by content, so the name of a Radiance file does not matter.
    # Pillow does not know it and cannot check its size.
    path = tmp_path / "screen.png"
    header = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 20 +X 20\n"
    path.write_bytes(header + b"\x80\x80\x80\x80" * 400)
    assert detect.cv2.imread(str(path)).shape == (20, 20, 3)
    with pytest.raises(OSError):
        Image.open(path)
    decoded = []
    monkeypatch.setattr(detect.cv2, "imread", lambda *args: decoded.append(args))
    assert detect.check_ocr_box(path) == ([], [])
    assert decoded == []


def test_readers_never_load_at_the_same_time(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch
) -> None:
    loads = []
    first_loads = threading.Event()
    first_done = threading.Event()
    overlap = threading.Event()

    def load(self: object, *_args: object, **_kwargs: object) -> None:
        loads.append(self)
        if len(loads) == 1:
            first_loads.set()
            overlap.wait(1)  # stay in the load while the others start
            first_done.set()
        elif not first_done.is_set():
            overlap.set()

    monkeypatch.setattr(reader, "__init__", load)
    results: list = []

    def detect_text() -> None:
        results.append(ocr_module.OCRProcessor().detect_text(IMAGE, timeout_seconds=10))

    region = detect.np.zeros((30, 70, 3), dtype="uint8")
    corners = [[0, 0], [60, 0], [60, 20], [0, 20]]
    threads = [threading.Thread(target=detect_text) for _ in range(3)]
    threads.append(threading.Thread(target=detect.process_text_box, args=(corners, region)))
    threads[0].start()
    assert first_loads.wait(10)
    for thread in threads[1:]:
        thread.start()
    for thread in threads:
        thread.join(20)
    assert not overlap.is_set()
    assert len(loads) == 2  # the shared reader once, and the one of process_text_box
    assert [found[0]["content"] for found in results] == ["Save"] * 3


def test_a_dumped_result_keeps_the_text() -> None:
    box = BoundingBox(x1=0, y1=0, x2=1, y2=1)
    result = ParseResult(
        elements=[TextElement(id=1, bbox=box, content="Save")],
        annotated_image_base64="",
        metadata=ParserMetadata(
            image_size=(1, 1), num_icons=0, num_text=1, device="cpu", ocr_enabled=True, latency=0
        ),
    )
    assert result.model_dump()["elements"][0]["content"] == "Save"
