"""WinArena getters answer the shipped tasks, and metrics grade what an agent can leave behind."""

import ast
import asyncio
import base64
import json
import sys
import types
import zipfile
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import pytest

from .test_winarena_isolation_and_grading import ADAPTER, waa  # noqa: F401
from .test_winarena_metrics import _load_metric

HOME = "C:\\Users\\Docker"


def _norm(path):
    return path.replace("/", "\\").rstrip("\\").lower()


class Windows:
    """A Windows VM: files, and PowerShell answers given by ``powershell(script)``."""

    def __init__(self, files=None, powershell=None):
        self.files = {_norm(path): (path, content) for path, content in (files or {}).items()}
        self.powershell = powershell
        self.scripts = []

    async def file_exists(self, path):
        return _norm(path) in self.files

    async def directory_exists(self, path):
        return any(key.startswith(_norm(path) + "\\") for key in self.files)

    async def read_bytes(self, path):
        if _norm(path) not in self.files:
            raise RuntimeError(f"Failed to read file: {path}")
        return self.files[_norm(path)][1]

    async def list_dir(self, path):
        prefix = _norm(path) + "\\"
        inside = [p[len(prefix) :] for k, (p, _) in self.files.items() if k.startswith(prefix)]
        if not inside:
            raise RuntimeError(f"no such directory: {path}")
        return sorted({name.replace("/", "\\").split("\\")[0] for name in inside})

    async def check_status(self):
        return True

    async def run_command(self, command, *, check=True):
        # cmd.exe ends a command at its first newline.
        assert "\n" not in command
        program, *options, encoded = command.split(" ")
        assert program == "powershell" and options[-1] == "-EncodedCommand"
        self.scripts.append(base64.b64decode(encoded).decode("utf-16-le"))
        answer = self.powershell(self.scripts[-1])
        if isinstance(answer, str):
            return SimpleNamespace(stdout=answer + "\r\n", stderr="", exit_code=0)
        return SimpleNamespace(stdout="", stderr="it broke", exit_code=1)


def _shipped(prefix):
    [path] = (ADAPTER / "data" / "examples").glob(f"*/{prefix}*.json")
    return json.loads(path.read_text())["evaluator"]


@pytest.fixture
def grade(waa):  # noqa: F811
    """Grade a shipped task on a VM."""
    waa.metrics.exact_match = lambda result, rules: float(result == rules["expected"])
    evaluator = waa.load("evaluator")

    def run(task, session):
        config = {**_shipped(task), "postconfig": []}
        return asyncio.run(evaluator.WAAEvaluator(session).evaluate(config))

    run.waa = waa
    run.error = evaluator.WAAEvaluationError
    return run


def _files(*paths, **contents):
    return {**{f"{HOME}\\{p}": b"x" for p in paths}, **contents}


LIBRARY = """<?xml version="1.0" encoding="UTF-8"?>
<libraryDescription xmlns="http://schemas.microsoft.com/windows/2009/library">
<searchConnectorDescriptionList>{}</searchConnectorDescriptionList></libraryDescription>"""


def _library(*folders):
    url = (
        "<searchConnectorDescription><simpleLocation><url>{}</url></simpleLocation>"
        "</searchConnectorDescription>"
    )
    path = f"{HOME}\\AppData\\Roaming\\Microsoft\\Windows\\Libraries\\Arena.library-ms"
    content = LIBRARY.format("".join(url.format(f"{HOME}\\Downloads\\{f}") for f in folders))
    return {path: content.encode()}


PICTURES = ["Pictures\\a.png", "Pictures\\B.PNG", "Pictures\\c.jpg"]
LIST = f"{HOME}\\Pictures\\png_files.txt"

#: Task, files on the VM, score.
FILE_TASKS = {
    "png names listed": ("016c9a9d", {**_files(*PICTURES), LIST: b"a.png\r\nB.PNG\r\n"}, 1.0),
    "png names in UTF-16": (
        "016c9a9d",
        {**_files(*PICTURES), LIST: "a.png\r\nB.PNG\r\n".encode("utf-16")},
        1.0,
    ),
    "png name missing": ("016c9a9d", {**_files(*PICTURES), LIST: b"a.png\r\n"}, 0.0),
    "no list": ("016c9a9d", _files(*PICTURES), 0.0),
    "docx archived": (
        "0c9dda13",
        _files("Documents\\Archive\\a.docx", "Documents\\Archive\\b.docx", "Documents\\c.txt"),
        1.0,
    ),
    "docx left": ("0c9dda13", _files("Documents\\Archive\\a.docx", "Documents\\b.docx"), 0.0),
    "docx deleted": ("0c9dda13", _files("Documents\\c.txt"), 0.0),
    "others archived": (
        "0c9dda13",
        _files("Documents\\Archive\\a.docx", "Documents\\Archive\\c.txt"),
        0.0,
    ),
    "text saved": ("2d292a2d", {f"{HOME}\\Desktop\\report.txt": b"in testing.bin"}, 1.0),
    "other text saved": ("2d292a2d", {f"{HOME}\\Desktop\\report.txt": b"nothing"}, 0.0),
    "text not saved": ("2d292a2d", {}, 0.0),
    "library": ("3bad5766", _library("Arena Docs", "Arena Code", "Arena Data"), 1.0),
    "library incomplete": ("3bad5766", _library("Arena Docs"), 0.0),
    "no library": ("3bad5766", {}, 0.0),
    "downloads moved": ("ac46b5cb", _files("OldDownloads\\Test\\example.txt"), 1.0),
    "downloads copied": (
        "ac46b5cb",
        _files("OldDownloads\\Test\\example.txt", "Downloads\\Test\\example.txt"),
        0.0,
    ),
    "downloads flattened": ("ac46b5cb", _files("OldDownloads\\example.txt"), 0.0),
}


@pytest.mark.parametrize("case", FILE_TASKS)
def test_file_explorer_tasks_are_graded_by_the_files(grade, case):
    task, files, score = FILE_TASKS[case]
    assert grade(task, Windows(files)) == score


@pytest.mark.parametrize(
    "task", ["e27984c7", "7c70e16b", "b12921b2", "f934d80d", "1876fe7f", "7AB09EF1"]
)
def test_file_explorer_tasks_that_ask_windows(grade, task):
    assert grade(task, Windows(powershell=lambda script: "True")) == 1.0
    assert grade(task, Windows(powershell=lambda script: "False")) == 0.0
    # A script that did not run says nothing about the file.
    with pytest.raises(grade.error):
        grade(task, Windows(powershell=lambda script: None))


def test_the_sort_order_is_the_windows_not_the_disks(grade):
    vm = Windows(powershell=lambda script: "True")
    grade("7c70e16b", vm)
    assert "SortColumns" in vm.scripts[0] and "Shell.Application" in vm.scripts[0]


def test_read_only_compares_rights_not_their_names(grade):
    """ "Modify" and "FullControl" do not contain the word "write"."""
    vm = Windows(powershell=lambda script: "True")
    grade("b12921b2", vm)
    assert "-band $write" in vm.scripts[0] and "AccessControlType" in vm.scripts[0]


def test_paths_are_quoted_for_powershell(waa):  # noqa: F811
    getters = waa.load("evaluators.getters_async")
    vm = Windows(powershell=lambda script: "True")
    path = 'C:\\it\'s $(calc) "here".txt'
    asyncio.run(getters.get_is_file_hidden(vm, {"file_path": path}))
    assert "'C:\\it''s $(calc) \"here\".txt'" in vm.scripts[0]


@pytest.mark.parametrize(
    ("names", "password", "score"),
    [
        (["OldProjects/example.txt"], "12345", 1.0),
        (["OldProjects/example.txt"], None, 0.0),
        (["OldProjects/example.txt"], "other", 0.0),
        (["example.txt"], "12345", 0.0),
    ],
)
def test_the_archive_has_to_open_with_the_password_only(grade, monkeypatch, names, password, score):
    class SevenZipFile:
        """py7zr's behavior: needs_password() is about the argument, not the archive."""

        def __init__(self, file, mode="r", *, password=None):
            self.given = password

        def __enter__(self):
            return self

        def __exit__(self, *exc):
            pass

        def needs_password(self):
            return self.given is not None or password is not None

        def readall(self):
            return names

        def extract(self, path, targets):
            if password is not None and self.given != password:
                raise ValueError("wrong password")
            for name in set(targets) & set(names):
                out = Path(path) / name
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_text("x")

    module = types.ModuleType("py7zr")
    module.SevenZipFile = SevenZipFile
    monkeypatch.setitem(sys.modules, "py7zr", module)
    archive = {f"{HOME}\\Desktop\\OldProjects.7z": b"7z"}
    assert grade("b0c9dac6", Windows(archive)) == score
    assert grade("b0c9dac6", Windows()) == 0.0


# -------------------------------------------------------------- other getters


@pytest.mark.parametrize(
    ("today", "expected"),
    [("2026-12-29", "2027-01-04"), ("2026-12-28", "2027-01-04"), ("2026-03-01", "2026-03-02")],
)
def test_relative_dates_are_filled_in(waa, monkeypatch, today, expected):  # noqa: F811
    misc = waa.load("evaluators.getters_async.misc")
    monkeypatch.setattr(
        misc, "datetime", mock.Mock(wraps=datetime, now=lambda: datetime.fromisoformat(today))
    )
    config = _shipped("82bc8d6a")["expected"]
    before = json.dumps(config)
    rules = asyncio.run(misc.get_rule_relativeTime(None, config))
    assert rules["expected"]["time"] == expected
    assert json.dumps(config) == before


@pytest.mark.parametrize(
    ("when", "start", "today", "expected"),
    [
        ("next Friday", "next Monday", "2026-12-29", "2027-01-08"),
        ("next Friday", "", "2026-12-29", "2027-01-01"),
        ("next Friday", "", "2027-01-01", "2027-01-08"),
        ("this Sunday", "this Saturday", "2026-12-29", "2027-01-03"),
        ("11th next month", "", "2026-12-29", "2027-01-11"),
        ("first monday four months later", "", "2026-08-10", "2026-12-07"),
    ],
)
def test_relative_days(waa, when, start, today, expected):  # noqa: F811
    misc = waa.load("evaluators.getters_async.misc")
    day = misc._absolute_day(when, datetime.fromisoformat(today), start)
    assert day.date().isoformat() == expected


def test_the_time_range_is_the_configured_one(waa):  # noqa: F811
    getters = waa.load("evaluators.getters_async")
    config = {"diff_range_in_minutes": "60"}
    assert asyncio.run(getters.get_time_diff_range(None, config)) == "60"


def test_the_wallpaper_is_a_local_file(grade):
    """compare_images opens paths."""
    seen = []
    grade.waa.metrics.compare_images = lambda a, b, **kw: seen.append(Path(a).read_bytes()) or 1.0
    getters = grade.waa.load("evaluators.getters_async")

    async def gold(session, config):
        return "gold.png"

    image = "C:\\wall.jpg"
    with mock.patch.dict(getters.ASYNC_GETTERS, cloud_file=gold):
        assert grade("efcf0d81", Windows({image: b"jpeg"}, lambda script: image)) == 1.0
        assert seen == [b"jpeg"]
        with pytest.raises(grade.error, match="wallpaper"):
            grade("efcf0d81", Windows(powershell=lambda script: None))


# ------------------------------------------------------------------- metrics


def _mocks(*names):
    return {name: {"__getattr__": lambda attr: mock.MagicMock()} for name in names}


@pytest.fixture
def match(monkeypatch):
    utils = _load_metric(
        monkeypatch,
        "utils",
        **_mocks(
            "formulas",
            "lxml",
            "lxml.cssselect",
            "lxml.etree",
            "xmltodict",
            "openpyxl",
            "openpyxl.cell",
            "openpyxl.cell.cell",
            "openpyxl.chart",
            "openpyxl.chart._chart",
            "openpyxl.formatting",
            "openpyxl.formatting.formatting",
            "openpyxl.pivot",
            "openpyxl.pivot.cache",
            "openpyxl.pivot.table",
            "openpyxl.styles",
            "openpyxl.styles.differential",
            "openpyxl.utils",
            "openpyxl.worksheet",
            "openpyxl.worksheet.cell_range",
            "openpyxl.worksheet.dimensions",
            "openpyxl.worksheet.filters",
            "openpyxl.worksheet.worksheet",
        ),
    )
    return utils._match_value_to_rule


@pytest.mark.parametrize("value", [None, "text"])
@pytest.mark.parametrize(
    "rule",
    [
        {"method": "ge", "ref": 1},
        {"method": "range.te", "ref": [0, 2]},
        {"method": "approx:0.1", "ref": 1.0},
    ],
)
def test_a_wrong_cell_is_wrong_not_ungradable(match, value, rule):
    assert match(value, rule) is False


@pytest.mark.parametrize("method", ["re", "re.I", "str_list_eq", "str_set_eq"])
@pytest.mark.parametrize("value", [None, 3.5])
def test_text_rules_on_cells_without_text(match, value, method):
    assert (
        match(value, {"method": method, "ref": "x" if method.startswith("re") else ["x"]}) is False
    )


def test_right_cells_still_match(match):
    assert match(2, {"method": "ge", "ref": 1.5}) is True
    assert match("b", {"method": "gt", "ref": "a"}) is True
    assert match(2, {"method": "range.te", "ref": [0, 2]}) is True
    assert match("ABC", {"method": "re.I", "ref": "b"}) is True
    assert match("a,b", {"method": "str_set_eq", "ref": ["b", "a"]}) is True


def test_thunderbird_folders_are_compared(monkeypatch, tmp_path):
    metric = _load_metric(
        monkeypatch,
        "thunderbird",
        **{"waa_evaluators.metrics.utils": {"_match_record": None, "_match_value_to_rule": None}},
    )
    mail = "From - Mon Jan 01 00:00:00 2026\nX-Mozilla-Status: 0001\nSubject: {}\n\nhi\n"
    for name in ("one", "two"):
        (tmp_path / name).write_text(mail.format(name))
    one, two = str(tmp_path / "one"), str(tmp_path / "two")
    assert metric.check_thunderbird_folder(one, one) == 1.0
    assert metric.check_thunderbird_folder(one, two) == 0.0


@pytest.mark.parametrize(
    ("content", "score"),
    [
        (b'{"a": 1, "b": 2}', 1.0),
        (b'\xef\xbb\xbf{"a": 1}', 1.0),
        (b'{"a": 2}', 0.0),
        (b'{"a": 1', 0.0),
        (b"[]", 0.0),
    ],
)
def test_broken_settings_are_a_wrong_answer(monkeypatch, tmp_path, content, score):
    vscode = _load_metric(monkeypatch, "vscode", pypdf={})
    path = tmp_path / "settings.json"
    path.write_bytes(content)
    assert vscode.check_json_settings(str(path), {"expected": {"a": 1}}) == score


def _document(*paragraphs):
    """Paragraphs of (text, font, strike) runs."""
    return SimpleNamespace(
        paragraphs=[
            SimpleNamespace(
                text="".join(text for text, _, _ in runs),
                runs=[
                    SimpleNamespace(text=text, font=SimpleNamespace(name=font, strike=strike))
                    for text, font, strike in runs
                ],
            )
            for runs in paragraphs
        ]
    )


@pytest.fixture
def docs(monkeypatch):
    tree = ast.parse((ADAPTER / "evaluators" / "metrics" / "docs.py").read_text())
    modules = {n.module for n in ast.walk(tree) if isinstance(n, ast.ImportFrom)}
    modules |= {a.name for n in ast.walk(tree) if isinstance(n, ast.Import) for a in n.names}
    heavy = {"docx", "odf", "PIL", "skimage", "rapidfuzz", "numpy", "fuzzywuzzy"}
    names = set()
    for module in modules:
        if module and module.split(".")[0] in heavy:
            parts = module.split(".")
            names |= {".".join(parts[: i + 1]) for i in range(len(parts))}
    module = _load_metric(monkeypatch, "docs", **_mocks(*names))
    module.compare_docx_files = lambda *a, **kw: 1
    module.Document = lambda document: document
    return module


def test_an_unformatted_last_paragraph_is_not_struck_through(docs):
    struck, plain = [("end", "Arial", True)], [("end", "Arial", None)]
    check = docs.evaluate_strike_through_last_paragraph
    assert check(_document(plain, struck), _document(plain, struck)) == 1
    assert check(_document(struck, []), _document(struck)) == 1
    assert check(_document(plain, []), _document(struck)) == 0
    assert check(_document([]), _document(struck)) == 0


def test_an_emptied_document_has_not_the_font(docs):
    rules = {"font_name": "Arial"}
    assert docs.compare_font_names(_document([("a", "Arial", None)]), rules) == 1
    assert docs.compare_font_names(_document([("a", "Times", None)]), rules) == 0
    assert docs.compare_font_names(_document([]), rules) == 0


def _docx(path, *highlighted):
    word = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
    runs = "".join(
        f'<w:r><w:rPr><w:highlight w:val="yellow"/></w:rPr><w:t>{text}</w:t></w:r>'
        for text in highlighted
    )
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr(
            "word/document.xml",
            f'<w:document xmlns:w="{word}"><w:body><w:p>{runs}</w:p></w:body></w:document>',
        )
    return str(path)


def test_an_emptied_document_is_not_centered(docs):
    assert docs.is_first_line_centered(_document()) == 0


def test_highlights_of_a_file_that_is_not_a_document(docs, tmp_path):
    gold = _docx(tmp_path / "gold.docx", "a")
    broken = tmp_path / "broken.docx"
    broken.write_bytes(b"")
    with zipfile.ZipFile(tmp_path / "bare.docx", "w"):
        pass
    assert docs.compare_highlighted_text(_docx(tmp_path / "same.docx", "a"), gold) == 1
    assert docs.compare_highlighted_text(_docx(tmp_path / "other.docx", "b"), gold) == 0
    assert docs.compare_highlighted_text(str(broken), gold) == 0
    assert docs.compare_highlighted_text(str(tmp_path / "bare.docx"), gold) == 0
    with pytest.raises(zipfile.BadZipFile):
        docs.compare_highlighted_text(gold, str(broken))


@pytest.mark.parametrize(
    ("content", "score"),
    [
        ("caf\u00e9\nend\n".encode(), 1.0),
        ("caf\u00e9\r\nend\r\n".encode("utf-8-sig"), 1.0),
        ("caf\u00e9\r\nend\r\n".encode("utf-16"), 1.0),
        (b"caf\xe9\nend\n", 0.0),
        (b"\xff\xfe\x00", 0.0),
        (b"", 0.0),
    ],
)
def test_text_is_compared_in_the_encodings_of_windows(monkeypatch, tmp_path, content, score):
    vscode = _load_metric(monkeypatch, "vscode", pypdf={})
    actual, expected = tmp_path / "actual.txt", tmp_path / "expected.txt"
    actual.write_bytes(content)
    expected.write_bytes("caf\u00e9\nend\n".encode())
    assert vscode.compare_text_file(str(actual), str(expected)) == score


def test_a_moved_original_is_a_wrong_answer(monkeypatch, tmp_path):
    vscode = _load_metric(monkeypatch, "vscode", pypdf={})
    (tmp_path / "copy.txt").write_text("text")
    assert vscode.compare_text_file(str(tmp_path / "copy.txt"), None) == 0.0


def _zip(path, **members):
    with zipfile.ZipFile(path, "w") as archive:
        for name, content in members.items():
            archive.writestr(name.replace("_", "."), content)
    return str(path)


def test_archives_that_cannot_be_read_are_a_wrong_answer(monkeypatch, tmp_path):
    def reader(stream):
        text = stream.read().decode()
        if text == "damaged":
            raise ValueError(text)
        return SimpleNamespace(pages=[SimpleNamespace(extract_text=lambda: text)])

    compare = _load_metric(monkeypatch, "vscode", pypdf={"PdfReader": reader}).compare_zip_files
    gold = _zip(tmp_path / "gold.zip", a_txt="content", b_pdf="page")
    assert compare(_zip(tmp_path / "same.zip", b_pdf="page", a_txt="content"), gold) == 1.0
    assert compare(_zip(tmp_path / "other.zip", a_txt="x", b_pdf="page"), gold) == 0.0
    assert compare(_zip(tmp_path / "fewer.zip", a_txt="content"), gold) == 0.0
    assert compare(_zip(tmp_path / "pdf.zip", a_txt="content", b_pdf="damaged"), gold) == 0.0

    garbage = tmp_path / "garbage.zip"
    garbage.write_bytes(b"not a zip")
    corrupt = tmp_path / "corrupt.zip"
    corrupt.write_bytes(Path(gold).read_bytes().replace(b"content", b"CONTENT"))
    encrypted = tmp_path / "encrypted.zip"
    data = bytearray(Path(gold).read_bytes())
    data[6] |= 1
    data[data.index(b"PK\x01\x02") + 8] |= 1
    encrypted.write_bytes(data)
    for path in (garbage, corrupt, encrypted):
        assert compare(str(path), gold) == 0.0
    with pytest.raises(zipfile.BadZipFile):
        compare(gold, str(garbage))


@pytest.mark.parametrize("examples", ["examples", "examples_noctxt"])
def test_the_backup_is_graded_under_the_name_the_task_asks_for(examples):
    task = "file_explorer/5548314e-d807-4e9e-97e9-b3a4f9fd634f-WOS.json"
    config = json.loads((ADAPTER / "data" / examples / task).read_text())
    name = config["evaluator"]["result"]["path"].split("\\")[-1]
    assert name.removesuffix(".zip") in config["instruction"]


# ----------------------------------------------------------------------- VLC


@pytest.fixture
def vlc(monkeypatch):
    names = (
        "acoustid cv2 imagehash librosa numpy fastdtw PIL PIL.Image scipy scipy.spatial "
        "scipy.spatial.distance skimage skimage.metrics"
    )
    module = _load_metric(monkeypatch, "vlc", **_mocks(*names.split()))
    module.Image.DecompressionBombError = type("DecompressionBombError", (Exception,), {})
    return module


BLACK = ";".join(["10"] * 12)


@pytest.mark.parametrize(
    ("check", "rule", "right", "default"),
    [
        (
            "is_vlc_recordings_folder",
            {"recording_file_path": "D:\\x"},
            "input-record-path=D:\\x",
            0,
        ),
        ("check_qt_bgcone", {"expected_qt_bgcone": 0}, "qt-bgcone=0", 0),
        ("check_qt_max_volume", {"expected_qt_max_volume": 100}, "qt-max-volume=100", 0),
        ("check_qt_minimal_view", {"expected_qt_minimal_view": 1}, "qt-minimal-view=1", 0),
        ("check_qt_video_resize", {"qt-video-autoresize": 0}, "qt-video-autoresize=0", 0),
        ("check_qt_video_resize", {"qt-video-autoresize": 1}, "qt-video-autoresize=1", 1),
        ("check_qt_slider_colours", {"type": "blackish"}, f"qt-slider-colours={BLACK}", 0),
        (
            "check_qt_slider_colours",
            {"type": "match", "expected_qt_slider_colours": BLACK},
            f"qt-slider-colours={BLACK}",
            0,
        ),
        (
            "check_global_key_play_pause",
            {"expected_global_key_play_pause": 1},
            "global-key-play-pause=Ctrl+p",
            0,
        ),
        (
            "check_one_instance_when_started_from_file",
            {"expected_one_instance_when_started_from_file": 0},
            "one-instance-when-started-from-file=0",
            0,
        ),
    ],
)
def test_vlc_settings_in_comments_are_not_set(vlc, tmp_path, check, rule, right, default):
    config = tmp_path / "vlcrc"

    def score(text):
        config.write_bytes(text)
        return getattr(vlc, check)(str(config), rule)

    line = right.encode()
    assert score(b"[qt]\n" + line + b"\r\n") == 1
    assert score(b"title=\xe9\n" + line + b"\n") == 1
    assert score(b"#" + line + b"\n") == default
    assert score(b"other-" + line + b"\n") == default
    assert score(b"") == default


@pytest.mark.parametrize("colours", ["", "10;10", "10;x", ";".join(["10"] * 11 + ["100"])])
def test_slider_colours_that_are_not_all_dark(vlc, tmp_path, colours):
    (tmp_path / "vlcrc").write_text(f"qt-slider-colours={colours}\n")
    assert vlc.check_qt_slider_colours(str(tmp_path / "vlcrc"), {"type": "blackish"}) == 0


def test_an_unreadable_image_is_a_wrong_answer(vlc):
    images = {"gold": (640, 480), "tiny": (6, 400), "good": (640, 480)}

    def load(path):
        if path not in images:
            raise OSError("cannot identify image file")
        image = mock.MagicMock(size=images[path])
        image.convert.return_value = image
        return image

    vlc.Image.open = load
    vlc.ssim = lambda a, b: 0.75
    assert vlc.compare_images("good", "gold") == 0.75
    assert vlc.compare_images("garbage", "gold") == 0
    assert vlc.compare_images("tiny", "gold") == 0
    vlc.ssim = lambda a, b: -0.5
    assert vlc.compare_images("good", "gold") == 0
    with pytest.raises(OSError):
        vlc.compare_images("good", "garbage")


def test_unreadable_audio_is_a_wrong_answer(vlc):
    def load(path):
        if path == "garbage":
            raise RuntimeError("Format not recognised")
        return "samples", 22050

    vlc.librosa.load = load
    vlc.fastdtw = lambda a, b, dist: (0, [])
    assert vlc.compare_audios("good", "gold") == 1
    assert vlc.compare_audios("garbage", "gold") == 0
    with pytest.raises(RuntimeError):
        vlc.compare_audios("good", "garbage")


def test_two_unreadable_videos_are_not_a_match(vlc):
    frames = {"gold": 3, "good": 3, "short": 2, "garbage": 0}

    def capture(path):
        left = iter(range(frames[path]))
        return SimpleNamespace(read=lambda: (next(left, None) is not None, None))

    vlc.cv2.VideoCapture = capture
    vlc.imagehash.phash = lambda frame: 0
    assert vlc.compare_videos("good", "gold")
    assert not vlc.compare_videos("short", "gold")
    assert not vlc.compare_videos("garbage", "gold")
    with pytest.raises(ValueError, match="no readable frame"):
        vlc.compare_videos("garbage", "garbage")


# --------------------------------------------------------- metrics on real books


@pytest.fixture
def utils(monkeypatch):
    for name in ("lxml", "cssselect", "openpyxl", "formulas", "xmltodict"):
        pytest.importorskip(name)
    return _load_metric(monkeypatch, "utils")


def test_cells_are_read_from_the_sheet_with_that_name(utils, tmp_path):
    """The number in a sheet's file name is not its sheetId once a sheet was deleted."""
    import openpyxl

    book = openpyxl.Workbook()
    book.active.title = "First"
    book.active["A1"] = "first"
    book.create_sheet("Second")["A1"] = "second"
    path, moved = tmp_path / "book.xlsx", tmp_path / "moved.xlsx"
    book.save(path)
    with zipfile.ZipFile(path) as old, zipfile.ZipFile(moved, "w") as new:
        for name in old.namelist():
            data = old.read(name)
            if name == "xl/workbook.xml":
                data = data.replace(b'sheetId="1"', b'sheetId="9"')
                data = data.replace(b'sheetId="2"', b'sheetId="1"')
            if name == "xl/worksheets/sheet1.xml":
                inline = b'<c r="A1" t="inlineStr"><is><t>first</t></is></c>'
                assert inline in data
                data = data.replace(inline, b'<c r="A1" t="s"><v>1</v></c>')
            new.writestr(name, data)
        namespace = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
        strings = f'<sst xmlns="{namespace}"><si><t/></si><si><t>first</t></si></sst>'
        new.writestr("xl/sharedStrings.xml", strings)
    assert utils.read_cell_value(str(moved), "First", "A1") == "first"
    assert utils.read_cell_value(str(moved), "Second", "A1") == "second"
    assert utils.read_cell_value(str(moved), "Deleted", "A1") is None
    assert utils.load_sparklines(str(moved), "First") == {}


def test_styles_of_plain_cells_and_single_cell_conditions(utils, tmp_path):
    import openpyxl
    from openpyxl.formatting.rule import FormulaRule
    from openpyxl.styles import Font, PatternFill

    book = openpyxl.Workbook()
    sheet = book.active
    sheet["A1"], sheet["B1"] = 5, 3
    sheet["A1"].font = Font(name="Arial")
    fill = PatternFill(bgColor="FFFF0000")
    sheet.conditional_formatting.add("A1:A1", FormulaRule(formula=["A1>$B$1"], fill=fill))
    path = str(tmp_path / "book.xlsx")
    book.save(path)
    props = ["bgcolor", "font_color", "font_name", "number_format"]
    styles = utils.load_xlsx_styles(openpyxl.load_workbook(path), "Sheet", path, props=props)
    assert styles["A1"] == ["FFFF0000", None, "Arial", "General"]
