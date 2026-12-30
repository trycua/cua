import logging
import os
import os.path
import zipfile
import zlib
from typing import Dict, TypeVar, Union

import lxml.html
from lxml.etree import LxmlError
from lxml.html import HtmlElement
from mutagen.easyid3 import EasyID3

from .general import diff_text_file
from .utils import _match_value_to_rule

logger = logging.getLogger("desktopenv.metric.others")


def process_epub(filename: str) -> Dict[str, str]:
    """The comparable members of an EPUB: member name -> normalized local copy.

    The names come from the archive, so they never become file names here.
    """
    base_dir: str = filename + ".dir"
    os.makedirs(base_dir, exist_ok=True)

    files: Dict[str, str] = {}
    with zipfile.ZipFile(filename, "r") as z_f:
        pages = {name for name in z_f.namelist() if name.endswith(".html")}
        for index, name in enumerate(["toc.ncx", "content.opf", *sorted(pages)]):
            contents: str = z_f.read(name).decode()
            if name in pages:
                html: HtmlElement = lxml.html.fromstring(
                    contents.replace("\n", "").replace("\r", "").encode()
                )
                contents = lxml.html.tostring(html, pretty_print=True, encoding="unicode")
            else:
                volatile = "navPoint" if name == "toc.ncx" else "dc:identifier"
                contents = "".join(
                    line + "\n" for line in contents.splitlines() if volatile not in line
                )
            files[name] = os.path.join(base_dir, str(index))
            with open(files[name], "w", encoding="utf-8") as out_f:
                out_f.write(contents)
    logger.debug("%s: %s", filename, files)
    return files


def compare_epub(result: str, expected: str) -> float:
    if result is None:
        return 0.0
    # A reference that cannot be read is a grader error, not a verdict.
    expected_files = process_epub(expected)
    try:
        result_files = process_epub(result)
    except (zipfile.BadZipFile, zlib.error, EOFError, KeyError, ValueError, LxmlError) as e:
        logger.debug("%s is not a usable EPUB: %r", result, e)
        return 0.0
    if result_files.keys() != expected_files.keys():
        return 0.0

    metric: float = 1.0
    for name, expected_file in expected_files.items():
        current_metric: float = diff_text_file(result_files[name], expected_file)
        logger.debug("%s: %f", name, current_metric)
        metric *= current_metric
    return metric


V = TypeVar("Value")


def check_mp3_meta(result: str, meta: Dict[str, Dict[str, Union[str, V]]]) -> bool:
    # checks using _match_value_to_rule
    if result is None:
        return 0.0

    id3_dict = EasyID3(result)
    metric: bool = True
    for k, r in meta.items():
        value = id3_dict.get(k, "")
        if isinstance(value, list):
            value: str = ",".join(value)
        logger.debug("%s.%s: %s", result, k, value)
        metric = metric and _match_value_to_rule(value, r)
    return float(metric)
