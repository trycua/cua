"""Offline tests of the OCR time limit, the image size limit and serialized results."""

import atexit
import base64
import io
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
    utils.plt.switch_backend("Agg")  # no window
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
    assert len(loads) == 1  # everything uses the shared reader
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


@pytest.fixture
def parser(reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch) -> detect.OmniParser:
    """A parser that finds "Save", one icon under that text and two icons elsewhere."""
    icons = [
        {"bbox": [0.1, 0.1, 0.5, 0.6], "confidence": 0.95},  # dropped: the text is in it
        {"bbox": [0.7, 0.1, 0.8, 0.3], "confidence": 0.5},
        {"bbox": [0.7, 0.7, 0.8, 0.9], "confidence": 0.99},
    ]
    parser = detect.OmniParser()
    monkeypatch.setattr(parser.detector, "detect_icons", lambda **_kwargs: icons)
    return parser


def test_the_id_of_an_element_is_the_number_drawn_on_it(
    parser: detect.OmniParser, monkeypatch: pytest.MonkeyPatch
) -> None:
    drawn = []
    monkeypatch.setattr(
        parser.visualizer,
        "draw_boxes",
        lambda image, detections, draw_config: drawn.extend(detections) or image,
    )
    _, elements = parser.process_image(IMAGE)
    # draw_boxes numbers the boxes from 1, in their order.
    assert [box["bbox"] for box in drawn] == [elem.bbox.coordinates for elem in elements]
    assert [elem.id for elem in elements] == [1, 2, 3]


def test_an_image_object_is_parsed_like_its_bytes(parser: detect.OmniParser) -> None:
    png = io.BytesIO()
    IMAGE.save(png, format="PNG")
    encoded = base64.b64encode(png.getvalue()).decode("ascii")
    results = [parser.parse(data) for data in (IMAGE, png.getvalue(), encoded)]
    for result in results:
        assert result.elements == results[0].elements
        assert result.parsed_content_list == results[0].parsed_content_list
        assert (result.width, result.height) == IMAGE.size


def test_the_ocr_helper_shows_only_the_last_image(helper) -> None:
    figure, axes = helper.plt.subplots()
    try:
        own = axes.imshow([[0, 1], [1, 0]])  # an image of the caller stays
        for width in (70, 80, 90):
            helper.check_ocr_box(Image.new("RGB", (width, 30)))
        assert axes.images[0] is own
        assert [image.get_array().shape for image in axes.images[1:]] == [(30, 90, 3)]
    finally:
        helper.plt.close(figure)


NAN = float("nan")
# EasyOCR adds a margin around slanted text and does not clip it to the image.
EDGE_RESULTS = [
    ([[-4.5, -2.0], [30.0, 1.0], [29.0, 15.0], [-5.5, 12.0]], "edge", 0.9),
    ([[50.0, 20.0], [74.0, 21.0], [73.0, 33.0], [49.0, 32.0]], "corner", 0.9),
    ([[NAN, NAN], [30.0, 5.0], [30.0, 15.0], [NAN, NAN]], "nowhere", 0.9),
    ([[80.0, 5.0], [90.0, 5.0], [90.0, 15.0], [80.0, 15.0]], "outside", 0.9),
]


def test_text_boxes_stay_inside_the_image(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch
) -> None:
    unsure = ([[1, 1], [9, 1], [9, 9], [1, 9]], "no confidence", NAN)
    monkeypatch.setattr(reader, "readtext", lambda *_args, **_kwargs: [*EDGE_RESULTS, unsure])
    found = ocr_module.OCRProcessor().detect_text(IMAGE)
    assert [text["content"] for text in found] == ["edge", "corner"]
    assert found[0]["bbox"] == pytest.approx([0, 0, 30 / 70, 15 / 30])
    assert found[1]["bbox"] == pytest.approx([49 / 70, 20 / 30, 1, 1])


def test_the_ocr_helper_keeps_its_boxes_inside_the_image(
    helper, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(helper.reader, "readtext", lambda *_a, **_k: EDGE_RESULTS, raising=False)
    (texts, boxes), _ = helper.check_ocr_box(IMAGE, output_bb_format="xyxy")
    assert texts == ["edge", "corner"]
    assert boxes == [(0, 0, 30, 15), (49, 20, 70, 30)]


@pytest.mark.parametrize("mode", ["RGB", "RGBA", "P"])
def test_the_reader_gets_the_channel_order_it_expects(
    helper, reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch, mode: str
) -> None:
    """EasyOCR reads arrays as BGR; in RGB order its grey image has the wrong contrast."""
    seen = []
    monkeypatch.setattr(
        reader, "readtext", lambda _self, image, **_kwargs: seen.append(image) or RESULTS
    )
    red = Image.new("RGB", (70, 30), (255, 0, 0)).convert(mode)
    ocr_module.OCRProcessor().detect_text(red)
    helper.check_ocr_box(red)
    assert [image[0, 0].tolist() for image in seen] == [[0, 0, 255]] * 2


def test_the_ocr_helper_shows_the_colours_of_the_image(helper) -> None:
    figure, axes = helper.plt.subplots()
    try:
        helper.check_ocr_box(Image.new("RGB", (70, 30), (255, 0, 0)))
        assert axes.images[0].get_array()[29, 69].tolist() == [255, 0, 0]
    finally:
        helper.plt.close(figure)


def test_a_text_box_outside_the_image_reads_nothing(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch
) -> None:
    regions = []
    monkeypatch.setattr(
        reader, "readtext", lambda _self, region, **_kwargs: regions.append(region) or RESULTS
    )
    image = detect.np.zeros((30, 70, 3), dtype="uint8")
    left = [[-20, 5], [-10, 5], [-10, 15], [-20, 15]]
    above = [[5, -20], [15, -20], [15, -10], [5, -10]]
    assert [detect.process_text_box(box, image) for box in (left, above)] == [None, None]
    assert regions == []


def test_text_boxes_share_one_reader(
    reader: type[FakeReader], monkeypatch: pytest.MonkeyPatch
) -> None:
    loads = []
    monkeypatch.setattr(reader, "__init__", lambda self, *_args, **_kwargs: loads.append(self))
    image = detect.np.zeros((30, 70, 3), dtype="uint8")
    box = [[10, 5], [30, 5], [30, 15], [10, 15]]
    for _ in range(3):
        assert detect.process_text_box(box, image) == ("Save", [8, 3, 32, 17], 0.9)
    assert len(loads) == 1


def test_a_box_of_numpy_numbers_is_x_y_width_height(helper) -> None:
    for dtype in ("int32", "float32"):
        box = detect.np.array([10, 20, 30, 40], dtype=dtype)
        assert tuple(helper.get_xywh(box)) == (10, 20, 30, 40)
        assert helper.get_xyxy(box) == (10, 20, 40, 60)


def test_a_result_takes_the_dump_options_of_pydantic() -> None:
    result = ParseResult(
        elements=[],
        annotated_image_base64="cGl4ZWxz",
        metadata=ParserMetadata(
            image_size=(2, 1), num_icons=0, num_text=0, device="cpu", ocr_enabled=True, latency=0
        ),
    )
    image = {"base64": "cGl4ZWxz", "width": 2, "height": 1}
    assert result.model_dump()["image"] == image
    dumped = result.model_dump(mode="json")
    assert dumped["metadata"]["image_size"] == [2, 1] and dumped["image"] == image
    small = result.model_dump(exclude={"annotated_image_base64", "image"})
    assert "cGl4ZWxz" not in str(small) and "metadata" in small
    assert result.model_dump(include={"elements"}) == {"elements": []}


def test_the_package_reports_its_own_version() -> None:
    from importlib.metadata import version

    import som

    assert som.__version__ == version("cua-som")
