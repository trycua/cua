import logging
import threading
import time
from concurrent.futures import Future
from concurrent.futures import TimeoutError as FutureTimeoutError
from typing import Any, Callable, Dict, List, TypeVar

import cv2
import easyocr
import numpy as np
import torch
from PIL import Image

from .models import clip_box

logger = logging.getLogger(__name__)


class TimeoutException(Exception):
    pass


_T = TypeVar("_T")

# EasyOCR readers are shared, so only one call runs at a time.
_ocr_slot = threading.Lock()

# EasyOCR downloads every model through the same "temp.zip", so two readers that load
# at once corrupt each other's files. Reentrant: _ensure_reader holds it for the cache.
_load_lock = threading.RLock()


def load_reader(**options: Any) -> easyocr.Reader:
    """Load an English EasyOCR reader, one at a time in this process."""
    with _load_lock:
        return easyocr.Reader(["en"], **options)


def run_with_timeout(func: Callable[[], _T], seconds: float) -> _T:
    """Return ``func()``; ``TimeoutException`` when it takes longer than ``seconds``.

    Works in every thread and on every platform, unlike ``SIGALRM``. Python
    cannot stop a running call: it ends in the background, and calls made until
    then wait for it within their own time limit. 0 means no limit.
    """
    deadline = time.monotonic() + seconds
    if not _ocr_slot.acquire(timeout=seconds if seconds else -1):
        raise TimeoutException("OCR process timed out")
    future: "Future[_T]" = Future()

    def work() -> None:
        try:
            result = func()
        except BaseException as e:
            _ocr_slot.release()
            future.set_exception(e)
        else:
            _ocr_slot.release()
            future.set_result(result)

    try:
        threading.Thread(target=work, name="som-ocr", daemon=True).start()
    except RuntimeError:  # No more threads
        _ocr_slot.release()
        raise
    try:
        return future.result(max(0.0, deadline - time.monotonic()) if seconds else None)
    except FutureTimeoutError as e:
        raise TimeoutException("OCR process timed out") from e


class OCRProcessor:
    """Class for handling OCR text detection."""

    _shared_reader = None  # Class-level shared reader instance

    def __init__(self):
        """Initialize the OCR processor."""
        self.reader = None
        # Determine best available device
        self.device = "cpu"
        if torch.cuda.is_available():
            self.device = "cuda"
        elif (
            hasattr(torch, "backends")
            and hasattr(torch.backends, "mps")
            and torch.backends.mps.is_available()
        ):
            self.device = "mps"
        logger.info(f"OCR processor initialized with device: {self.device}")

    def _ensure_reader(self):
        """Ensure EasyOCR reader is initialized.

        Uses a class-level cached reader to avoid reinitializing on every instance.
        """
        with _load_lock:
            # First check if we already have a class-level reader
            if OCRProcessor._shared_reader is not None:
                self.reader = OCRProcessor._shared_reader
                return

            # Otherwise initialize a new one
            if self.reader is None:
                try:
                    logger.info("Initializing EasyOCR reader...")

                    # Use GPU if available
                    use_gpu = self.device in ["cuda", "mps"]
                    self.reader = load_reader(gpu=use_gpu)

                    # Verify reader initialization
                    if self.reader is None:
                        raise ValueError("Failed to initialize EasyOCR reader")

                    # Cache the reader at class level
                    OCRProcessor._shared_reader = self.reader

                    logger.info(f"EasyOCR reader initialized successfully with GPU={use_gpu}")
                except Exception as e:
                    logger.error(f"Failed to initialize EasyOCR reader: {str(e)}")
                    # Set to a placeholder that will be checked
                    self.reader = None
                    raise RuntimeError(f"EasyOCR initialization failed: {str(e)}") from e

    def detect_text(
        self, image: Image.Image, confidence_threshold: float = 0.5, timeout_seconds: int = 5
    ) -> List[Dict[str, Any]]:
        """Detect text in an image using EasyOCR.

        Args:
            image: PIL Image to process
            confidence_threshold: Minimum confidence for text detection
            timeout_seconds: Maximum time to wait for OCR, in every thread (0: no limit)

        Returns:
            List of text detection dictionaries
        """
        try:
            # Try to initialize reader, catch any exceptions
            try:
                self._ensure_reader()
            except Exception as e:
                logger.error(f"Failed to initialize OCR reader: {str(e)}")
                return []

            # Ensure reader was properly initialized
            if self.reader is None:
                logger.error("OCR reader is None after initialization")
                return []

            # EasyOCR takes arrays in BGR channel order
            image_np = cv2.cvtColor(np.array(image.convert("RGB")), cv2.COLOR_RGB2BGR)

            try:
                reader = self.reader
                results = run_with_timeout(
                    lambda: reader.readtext(
                        image_np, paragraph=False, text_threshold=confidence_threshold
                    ),
                    timeout_seconds,
                )
            except TimeoutException:
                logger.warning("OCR timed out")
                return []
            except Exception as e:
                logger.warning(f"OCR failed: {str(e)}")
                return []

            detections = []
            img_width, img_height = image.size

            for box, text, conf in results:
                # Ensure conf is float
                conf_float = float(conf)
                if not conf_float >= confidence_threshold:  # also NaN
                    continue

                # Convert box format to [x1, y1, x2, y2]
                # Ensure box points are properly typed as float
                xs = [float(point[0]) for point in box]
                ys = [float(point[1]) for point in box]
                # The margin around slanted text reaches past the edge of the image
                clipped = clip_box(min(xs), min(ys), max(xs), max(ys), img_width, img_height)
                if clipped is None:
                    continue
                x1, y1, x2, y2 = clipped

                detections.append(
                    {
                        "type": "text",
                        "bbox": [x1 / img_width, y1 / img_height, x2 / img_width, y2 / img_height],
                        "content": text,
                        "confidence": conf,
                        "interactivity": False,  # Text is typically non-interactive
                    }
                )

            return detections
        except Exception as e:
            logger.error(f"Unexpected error in OCR processing: {str(e)}")
            return []
