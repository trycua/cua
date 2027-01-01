"""Offline tests for bounding box annotation and label drawing."""

import atexit
import os
import shutil
import tempfile
from unittest.mock import patch

from PIL import Image

# Keep ultralytics and huggingface_hub strictly offline before importing som.
os.environ.setdefault("HF_HUB_OFFLINE", "1")
os.environ.setdefault("YOLO_OFFLINE", "true")
if "YOLO_CONFIG_DIR" not in os.environ:
    _yolo_config_dir = tempfile.mkdtemp(prefix="som-test-yolo-")
    os.environ["YOLO_CONFIG_DIR"] = _yolo_config_dir
    atexit.register(shutil.rmtree, _yolo_config_dir, True)

from som.visualization import BoxAnnotator, _load_default_font  # noqa: E402

# Keep the first box far enough below the top edge so large labels stay above it.
DETECTIONS = [
    {"type": "icon", "bbox": [0.3, 0.4, 0.7, 0.6], "confidence": 0.9, "content": None},
    {"type": "text", "bbox": [0.1, 0.7, 0.3, 0.85], "confidence": 0.8, "content": "OK"},
]


def _make_annotators() -> list[tuple[str, BoxAnnotator]]:
    """Return annotators covering system font, no font, and unreadable font fallback."""
    system = BoxAnnotator()
    fallback = BoxAnnotator()
    fallback.default_font = None
    broken = BoxAnnotator()
    broken.default_font = "/nonexistent/font.ttf"
    return [("system", system), ("fallback", fallback), ("broken", broken)]


def _label_height(annotator: BoxAnnotator, image: Image.Image, draw_config: dict) -> int:
    """Return the pixel height of the label box drawn above the first detection."""
    detection = DETECTIONS[0]
    y1 = int(detection["bbox"][1] * image.height)
    annotated = annotator.draw_boxes(image.copy(), [detection], draw_config)
    rows_with_label = [
        y
        for y in range(y1)
        if any(annotated.getpixel((x, y)) != (0, 0, 0) for x in range(annotated.width))
    ]
    assert rows_with_label, f"Expected label pixels above y={y1} for config {draw_config}"
    return rows_with_label[-1] - rows_with_label[0] + 1


def _box_border_pixels(annotator: BoxAnnotator, image: Image.Image, draw_config: dict) -> int:
    """Count non-black pixels inside the first detection's bounding box region."""
    detection = DETECTIONS[0]
    x1, y1, x2, y2 = (
        int(coord * dim)
        for coord, dim in zip(detection["bbox"], [image.width, image.height] * 2, strict=True)
    )
    annotated = annotator.draw_boxes(image.copy(), [detection], draw_config)
    return sum(
        1
        for y in range(y1, y2 + 1)
        for x in range(x1, x2 + 1)
        if annotated.getpixel((x, y)) != (0, 0, 0)
    )


def test_draw_config_font_size_is_applied() -> None:
    """Labels must scale with draw_config font_size, including on fallback fonts."""
    image = Image.new("RGB", (400, 400))
    small_config = {"font_size": 10, "box_thickness": 1, "text_padding": 4}
    large_config = {"font_size": 30, "box_thickness": 1, "text_padding": 4}
    for mode, annotator in _make_annotators():
        small_height = _label_height(annotator, image, small_config)
        large_height = _label_height(annotator, image, large_config)
        assert large_height > small_height, (
            f"draw_config font_size ignored ({mode}): "
            f"font_size=30 gave height {large_height}, font_size=10 gave {small_height}"
        )


def test_draw_config_text_padding_is_applied() -> None:
    """Label box size must follow draw_config text_padding, not stay hardcoded."""
    image = Image.new("RGB", (400, 400))
    compact_config = {"font_size": 12, "box_thickness": 1, "text_padding": 4}
    padded_config = {"font_size": 12, "box_thickness": 1, "text_padding": 12}
    for mode, annotator in _make_annotators():
        compact_height = _label_height(annotator, image, compact_config)
        padded_height = _label_height(annotator, image, padded_config)
        assert padded_height - compact_height == 16, (
            f"draw_config text_padding ignored ({mode}): "
            f"padding=12 gave height {padded_height}, padding=4 gave {compact_height}"
        )


def test_draw_config_box_thickness_is_applied() -> None:
    """Bounding box stroke width must follow draw_config, not stay hardcoded."""
    image = Image.new("RGB", (400, 400))
    thin_config = {"font_size": 12, "box_thickness": 1, "text_padding": 4}
    thick_config = {"font_size": 12, "box_thickness": 6, "text_padding": 4}
    for mode, annotator in _make_annotators():
        thin = _box_border_pixels(annotator, image, thin_config)
        thick = _box_border_pixels(annotator, image, thick_config)
        assert thick > thin, (
            f"draw_config box_thickness ignored ({mode}): "
            f"thickness=6 drew {thick} px, thickness=1 drew {thin} px"
        )


def test_colors_are_consistent_across_calls() -> None:
    """The first detection must get the same non-black color on repeated calls."""
    image = Image.new("RGB", (200, 200))
    config = {"font_size": 12, "box_thickness": 2, "text_padding": 4}
    bx1 = int(DETECTIONS[0]["bbox"][0] * image.width)
    by1 = int(DETECTIONS[0]["bbox"][1] * image.height)

    for mode, annotator in _make_annotators():
        first_call = annotator.draw_boxes(image.copy(), DETECTIONS, config)
        second_call = annotator.draw_boxes(image.copy(), DETECTIONS, config)
        first_color = first_call.getpixel((bx1, by1))
        second_color = second_call.getpixel((bx1, by1))
        assert first_color != (0, 0, 0), f"expected box stroke at ({bx1}, {by1}) ({mode})"
        assert first_color == second_color, (
            f"color_index is not reset between calls ({mode}): "
            f"first={first_color}, second={second_color}"
        )


def test_draw_config_coerces_none_and_float_values() -> None:
    """Missing, None, and float values in draw_config are coerced without failing."""
    image = Image.new("RGB", (400, 400))
    annotator = BoxAnnotator()
    annotator.default_font = None

    default_height = _label_height(annotator, image, {})
    none_height = _label_height(
        annotator,
        image,
        {"font_size": None, "text_padding": None, "box_thickness": None},
    )
    assert none_height == default_height

    float_height = _label_height(
        annotator,
        image,
        {"font_size": 14.9, "text_padding": 5.8, "box_thickness": 2.9},
    )
    int_height = _label_height(
        annotator,
        image,
        {"font_size": 14, "text_padding": 5, "box_thickness": 2},
    )
    assert float_height == int_height


def test_load_default_font_falls_back_only_on_type_error() -> None:
    """Older Pillow without the size keyword falls back to load_default() on TypeError."""
    sentinel = object()
    calls: list[dict] = []

    def fake_load_default(**kwargs: object) -> object:
        calls.append(kwargs)
        if kwargs:
            raise TypeError("load_default() got an unexpected keyword argument 'size'")
        return sentinel

    with patch("som.visualization.ImageFont.load_default", side_effect=fake_load_default):
        assert _load_default_font(20) is sentinel
    assert calls == [{"size": 20}, {}]

    with patch("som.visualization.ImageFont.load_default", side_effect=RuntimeError("boom")):
        try:
            _load_default_font(20)
        except RuntimeError as exc:
            assert str(exc) == "boom"
        else:
            raise AssertionError("Expected RuntimeError to propagate")
