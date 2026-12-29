import copy
import importlib.util
import json
import logging
import re
import sys
from pathlib import Path
from typing import Dict

from ..text import decode_text

logger = logging.getLogger("desktopenv.metric.vscode")


def check_json_keybindings(actual: str, expected: str, **options) -> float:
    """
    Args:
        actual (str): path to result text file
        expected (str): expected dict{}

    Return:
        float: the score
    """

    def direct_load_json(fp):
        try:
            with open(fp, "r") as f:
                data = json.load(f)
            return data
        except Exception:
            return None

    def skip_first_line_load_json(fp):
        try:
            with open(fp, "r") as f:
                f.readline()
                data = json.load(f)
            return data
        except Exception:
            return None

    for func in [direct_load_json, skip_first_line_load_json]:
        data = func(actual)
        if data is not None and isinstance(data, list):
            break
    else:
        return 0.0
    expected = expected["expected"]
    if expected in data:
        return 1.0
    else:
        return 0.0


def check_json_settings(actual: str, expected: str, **options) -> float:
    """
    Args:
        actual (str): path to result text file
        expected (dict): expected dict{}, containing key "expect"

    Return:
        float: the score
    """
    if not actual:
        return 0.0

    try:
        with open(actual, "r", encoding="utf-8-sig") as f:
            data = json.load(f)
    except ValueError as e:
        logger.info("The settings file is not JSON: %s", e)
        return 0.0
    if not isinstance(data, dict):
        return 0.0

    expect = expected["expected"]
    data_copy = copy.deepcopy(data)
    data_copy.update(expect)
    if data == data_copy:
        return 1.0
    else:
        return 0.0


def _read_text(path: str) -> str:
    text = decode_text(Path(path).read_bytes())
    return text.replace("\r\n", "\n").replace("\r", "\n")


def compare_text_file(actual: str, expected: str, **options) -> float:
    """
    Args:
        actual (str): path to result text file
        expected (str): path to gold text file

    Return:
        float: the score
    """
    # The expected file can be one of the VM, which the agent can have removed.
    if not actual or not expected:
        return 0.0

    actual_text = _read_text(actual)
    expected_text = _read_text(expected)

    ignore_blanks = options.get("ignore_blanks", False)
    if ignore_blanks:
        actual_text = re.sub(r"[\t\n]", " ", actual_text).strip()
        actual_text = re.sub(r"\s+", " ", actual_text)
        expected_text = re.sub(r"[\t\n]", " ", expected_text).strip()
        expected_text = re.sub(r"\s+", " ", expected_text)

    ignore_case = options.get("ignore_case", False)
    if ignore_case:
        actual_text = actual_text.lower()
        expected_text = expected_text.lower()

    if actual_text == expected_text:
        return 1.0
    return 0.0


import io  # noqa: E402
import lzma  # noqa: E402
import zipfile  # noqa: E402
import zlib  # noqa: E402
from difflib import SequenceMatcher  # noqa: E402

import pypdf  # noqa: E402


def compare_pdf_content(content1, content2, text_similarity_threshold):
    def extract_text_from_pdf(content):
        # In memory: parallel runs share the working directory.
        pdf_reader = pypdf.PdfReader(io.BytesIO(content))
        return "".join(page.extract_text() for page in pdf_reader.pages)

    text2 = extract_text_from_pdf(content2)
    try:
        text1 = extract_text_from_pdf(content1)
    except Exception as e:  # pypdf lets many types through on a damaged file
        logger.info("The file is not a PDF: %s", e)
        return False

    similarity_ratio = SequenceMatcher(None, text1, text2).ratio()

    return similarity_ratio >= text_similarity_threshold


def compare_zip_files(actual: str, expected: str, **options) -> float:
    """
    Args:
        actual (str): path to result zip file
        expected (str): path to gold zip file

    Return:
        float: the score
    """
    if not actual:
        return 0.0

    with zipfile.ZipFile(expected, "r") as zip_file2:
        contents2 = {name: zip_file2.read(name) for name in zip_file2.namelist()}
    try:
        with zipfile.ZipFile(actual, "r") as zip_file1:
            if set(zip_file1.namelist()) != set(contents2):
                return 0.0
            contents1 = {name: zip_file1.read(name) for name in contents2}
    # RuntimeError: a password or an unsupported compression
    except (zipfile.BadZipFile, RuntimeError, EOFError, zlib.error, lzma.LZMAError) as e:
        logger.info("The archive cannot be read: %s", e)
        return 0.0

    for file_name, content2 in contents2.items():
        content1 = contents1[file_name]
        if file_name.lower().endswith(".pdf"):
            if not compare_pdf_content(content1, content2, 0.95):
                return 0.0
        elif content1 != content2:
            return 0.0
    return 1.0


def compare_config(actual: str, rules: Dict, **options) -> float:
    print("actual:", actual)
    if not actual:
        return 0.0

    with open(actual) as f1:
        actual_text = f1.read()

    print("actual_text:", actual_text)
    if actual_text == rules["expected"]:
        return 1.0
    return 0.0


def compare_answer(actual: str, rules: Dict, **options) -> float:
    """
    Args:
        actual (str): result string
        expected (str): gold string

    Return:
        float: the score
    """
    if not actual:
        return 0.0

    if actual == rules["expected"]:
        return 1.0

    # TODO: can use text embedding to get non-zero return
    return 0.0


def is_extension_installed(actual: str, rules: Dict, **options):
    if rules["type"] == "contain":
        if rules["expected"] in actual:
            return 1.0
        return 0.0
    elif rules["type"] == "not_contain":
        if rules["expected"] not in actual:
            return 1.0
        return 0.0
    else:
        raise NotImplementedError


def check_python_file_by_test_suite(actual_files, test_file, **options) -> float:
    """Check the python file by running the test suite in the given test file."""

    test_function_name = options.get("test_function_name", "test")
    # Create a unique module name, it can be arbitrary but must be unique in the current runtime environment
    module_name = "dynamic_module"

    # Load the module from the given file path
    spec = importlib.util.spec_from_file_location(module_name, test_file)
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module  # Add the loaded module to sys.modules
    spec.loader.exec_module(module)  # Execute the module to make its content available

    # Retrieve the function by name from the loaded module and execute it
    test_function = getattr(module, test_function_name)
    try:
        if test_function():
            return 1.0
        else:
            return 0.0
    except Exception:
        return 0.0


def check_python_file_by_gold_file(actual_files, gold_file: str, **options) -> float:
    pass


def check_html_background_image(src_path: str, rule: Dict = None) -> float:
    """
    Check if the background image is correctly set.
    multi-app:bb7db4c2-30b5-4be7-8dd7-b8c4ec7d3108
    """
    if not src_path:
        return 0.0

    from bs4 import BeautifulSoup

    with open(src_path, "r") as f:
        html_content = f.read()
    soup = BeautifulSoup(html_content, "html.parser")
    styles = soup.find_all("style")
    for style in styles:
        if f'background-image: url(\'{rule["value"]}\')' in style.text:
            return 1.0
    return 0.0


def compare_result_files(src_path, tgt_path):
    """
    Compare whether the content of two files are the same.
    multi-app:7f35355e-02a6-45b5-b140-f0be698bcf85
    """
    if not src_path or not tgt_path:
        return 0.0

    with open(src_path, "r") as f:
        src_content = f.read().strip()
    with open(tgt_path, "r") as f:
        tgt_content = f.read().strip()
    try:
        # Compare the content as numbers
        tgt_content_num = float(tgt_content)
        if tgt_content in src_content:
            # If the content of tgt is in src, return 1.0 since output src might be
            # a superset(language description+number) of tgt
            return 1.0
        src_content_num = float(src_content)
        if abs(src_content_num - tgt_content_num) < 1e-4:
            return 1.0
        return 0.0
    except Exception:
        if src_content == tgt_content:
            return 1.0
    return 0.0
