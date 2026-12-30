import logging
import time
from numbers import Real
from typing import Any, List, Optional, Sequence, Tuple, Union, cast

import cv2
import matplotlib.pyplot as plt
import numpy as np
from PIL import Image

from ..models import clip_box
from ..ocr import TimeoutException, load_reader, run_with_timeout

logger = logging.getLogger(__name__)

# Marks the image that check_ocr_box shows, among those the caller has in the same axes
_SHOWN_IMAGE_GID = "som-ocr-result"

# Initialize EasyOCR with optimized settings
logger.info("Initializing EasyOCR with optimized settings...")
reader = load_reader(
    gpu=True,  # Use GPU if available
    model_storage_directory=None,  # Use default directory
    download_enabled=True,
    detector=True,  # Enable text detection
    recognizer=True,  # Enable text recognition
    verbose=False,  # Disable verbose output
    quantize=True,  # Enable quantization for faster inference
    cudnn_benchmark=True,  # Enable cuDNN benchmarking
)
logger.info("EasyOCR initialization complete")


def check_ocr_box(
    image_source: Union[str, Image.Image],
    display_img=True,
    output_bb_format="xywh",
    goal_filtering=None,
    easyocr_args=None,
    use_paddleocr=False,
) -> Tuple[Tuple[List[str], List[Tuple[float, float, float, float]]], Optional[Any]]:
    """Check OCR box using EasyOCR with optimized settings.

    Args:
        image_source: Either a file path or PIL Image
        display_img: Whether to display the annotated image
        output_bb_format: Format for bounding boxes ('xywh' or 'xyxy')
        goal_filtering: Optional filtering of results
        easyocr_args: Arguments for EasyOCR
        use_paddleocr: Ignored (kept for backward compatibility)

    Returns:
        Tuple containing:
        - Tuple of (text_list, bounding_boxes)
        - goal_filtering value
    """
    if output_bb_format not in ("xywh", "xyxy"):
        raise ValueError(f"output_bb_format must be 'xywh' or 'xyxy', not {output_bb_format!r}")
    logger.info("Starting OCR processing...")
    start_time = time.time()

    if isinstance(image_source, str):
        logger.info(f"Loading image from path: {image_source}")
        image_source = Image.open(image_source)
    if image_source.mode != "RGB":
        logger.info(f"Converting {image_source.mode} image to RGB")
        image_source = image_source.convert("RGB")
    # EasyOCR takes arrays in BGR channel order
    image_np = cv2.cvtColor(np.array(image_source), cv2.COLOR_RGB2BGR)
    w, h = image_source.size
    logger.info(f"Image size: {w}x{h}")

    # Default EasyOCR arguments optimized for speed
    default_args = {
        "paragraph": False,  # Disable paragraph detection
        "text_threshold": 0.5,  # Confidence threshold
        "link_threshold": 0.4,  # Text link threshold
        "canvas_size": 2560,  # Max image size
        "mag_ratio": 1.0,  # Magnification ratio
        "slope_ths": 0.1,  # Slope threshold
        "ycenter_ths": 0.5,  # Y-center threshold
        "height_ths": 0.5,  # Height threshold
        "width_ths": 0.5,  # Width threshold
        "add_margin": 0.1,  # Margin around text
        "min_size": 20,  # Minimum text size
    }

    # Update with user-provided arguments
    if easyocr_args:
        logger.info(f"Using custom EasyOCR arguments: {easyocr_args}")
        default_args.update(easyocr_args)

    try:
        # Use EasyOCR with timeout
        logger.info("Starting EasyOCR detection with 5 second timeout...")
        # EasyOCR's readtext returns a list of tuples, where each tuple is (bbox, text, confidence)
        raw_result = run_with_timeout(lambda: reader.readtext(image_np, **default_args), 5)
        result = cast(Sequence[Tuple[List[Tuple[float, float]], str, float]], raw_result)
        coord = []
        text = []
        for item in result:  # item[0] is the bbox coordinates, item[1] the text content
            # The margin around slanted text reaches past the edge of the image
            box = clip_box(*get_xyxy(item[0]), w, h)
            if box is not None:
                coord.append([box[:2], box[2:]])
                text.append(item[1])
        logger.info(f"OCR completed successfully. Found {len(text)} text regions")

    except TimeoutException:
        logger.error("OCR processing timed out after 5 seconds")
        coord = []
        text = []
    except Exception as e:
        logger.error(f"OCR processing failed with error: {str(e)}")
        coord = []
        text = []

    processing_time = time.time() - start_time
    logger.info(f"Total OCR processing time: {processing_time:.2f} seconds")

    if display_img:
        logger.info("Creating visualization of OCR results...")
        opencv_img = image_np.copy()
        for item in coord:
            x, y, a, b = get_xywh(item)
            # Convert float coordinates to integers for cv2.rectangle
            x_val = cast(float, x)
            y_val = cast(float, y)
            a_val = cast(float, a)
            b_val = cast(float, b)
            x_int, y_int = int(x_val), int(y_val)
            a_int, b_int = int(a_val), int(b_val)
            cv2.rectangle(
                opencv_img, (x_int, y_int), (x_int + a_int, y_int + b_int), (0, 255, 0), 2
            )
        # The axes keep every image. Without this, each call would hold one more
        # screenshot, and a larger earlier one would show behind the new one.
        for shown in plt.gca().get_images():
            if shown.get_gid() == _SHOWN_IMAGE_GID:
                shown.remove()
        plt.imshow(cv2.cvtColor(opencv_img, cv2.COLOR_BGR2RGB), gid=_SHOWN_IMAGE_GID)

    if output_bb_format == "xywh":
        bb = [get_xywh(item) for item in coord]
    else:
        bb = [get_xyxy(item) for item in coord]

    # Cast the bounding boxes to the expected type
    bb = cast(List[Tuple[float, float, float, float]], bb)

    logger.info("OCR processing complete")
    return (text, bb), goal_filtering


def get_xywh(box):
    """
    Convert a bounding box to xywh format (x, y, width, height).

    Args:
        box: Four numbers (already xywh), two corners, or a list of points

    Returns:
        Tuple of (x, y, width, height)
    """
    # Handle different input formats
    if len(box) == 4:
        if isinstance(box[0], Real) and isinstance(box[2], Real):
            # Already in xywh format
            return box
    elif len(box) == 2:
        # Format like [[x1,y1],[x2,y2]] from some OCR engines
        (x1, y1), (x2, y2) = box
        return x1, y1, x2 - x1, y2 - y1

    # Default case - try to convert assuming it's a list of points
    x_coords = [p[0] for p in box]
    y_coords = [p[1] for p in box]
    x1, y1 = min(x_coords), min(y_coords)
    width, height = max(x_coords) - x1, max(y_coords) - y1
    return x1, y1, width, height


def get_xyxy(box):
    """
    Convert a bounding box to xyxy format (x1, y1, x2, y2).

    Args:
        box: Bounding box coordinates (various formats supported)

    Returns:
        Tuple of (x1, y1, x2, y2)
    """
    # Get xywh first, then convert to xyxy
    x, y, w, h = get_xywh(box)
    return x, y, x + w, y + h
