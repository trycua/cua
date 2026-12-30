"""SOM - Computer Vision and OCR library for detecting and analyzing UI elements."""

from importlib.metadata import PackageNotFoundError, version

try:
    __version__ = version("cua-som")
except PackageNotFoundError:  # run from a source tree that is not installed
    __version__ = "unknown"

from .detect import OmniParser
from .models import (
    BoundingBox,
    IconElement,
    ParseResult,
    ParserMetadata,
    TextElement,
    UIElement,
)

__all__ = [
    "OmniParser",
    "BoundingBox",
    "UIElement",
    "IconElement",
    "TextElement",
    "ParserMetadata",
    "ParseResult",
]
