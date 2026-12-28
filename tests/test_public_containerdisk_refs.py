import json
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW_NAME = "ci-public-containerdisk-refs.yml"
WORKFLOW_PATH = ROOT / ".github" / "workflows" / WORKFLOW_NAME
CI_AREAS_PATH = ROOT / ".github" / "ci-areas.json"
PRIVATE_REGISTRY = "296062593712.dkr.ecr.us-west-2.amazonaws.com"
PRIVATE_REPOSITORIES = (
    f"{PRIVATE_REGISTRY}/desktop-workspace-duo",
    f"{PRIVATE_REGISTRY}/cua-server-windows",
)
PATH_FILTER_KEYS = frozenset({"paths", "paths-ignore"})
EMPTY_YAML_VALUES = frozenset({"", "{}", "null", "~"})


def _strip_yaml_comment(line: str) -> str:
    in_quote: str | None = None
    for index, char in enumerate(line):
        if in_quote:
            if char == in_quote and (in_quote == "'" or line[index - 1] != "\\"):
                in_quote = None
        elif char in ("'", '"'):
            in_quote = char
        elif char == "#" and (index == 0 or line[index - 1].isspace()):
            return line[:index]
    return line


def _unquote(token: str) -> str:
    token = token.strip()
    if len(token) >= 2 and token[0] == token[-1] and token[0] in ("'", '"'):
        return token[1:-1]
    return token


def _split_mapping_line(stripped: str) -> tuple[str, str]:
    in_quote: str | None = None
    for index, char in enumerate(stripped):
        if in_quote:
            if char == in_quote and (in_quote == "'" or stripped[index - 1] != "\\"):
                in_quote = None
        elif char in ("'", '"'):
            in_quote = char
        elif char == ":" and (index + 1 == len(stripped) or stripped[index + 1].isspace()):
            return _unquote(stripped[:index]), stripped[index + 1 :].strip()
    raise ValueError(f"Expected YAML mapping entry, got: {stripped!r}")


def _workflow_event_filters(workflow_text: str) -> dict[str, set[str]]:
    """Return the option keys configured on each top-level `on:` event.

    Uses only the Python standard library because the guard workflow runs on
    bare `python3`. Fails closed on unsupported inline YAML under `on:` so a
    flow-style `paths:` filter cannot slip past silently.
    """
    lines = workflow_text.splitlines()
    on_index: int | None = None
    on_value = ""
    for index, raw_line in enumerate(lines):
        cleaned = _strip_yaml_comment(raw_line).rstrip()
        if not cleaned or cleaned[0].isspace():
            continue
        key, value = _split_mapping_line(cleaned)
        if key == "on":
            on_index = index
            on_value = value
            break
    if on_index is None:
        raise ValueError("Workflow is missing a top-level `on:` trigger block")

    if on_value:
        if on_value.startswith("[") and on_value.endswith("]"):
            events: dict[str, set[str]] = {}
            for item in on_value[1:-1].split(","):
                name = _unquote(item)
                if not name or any(ch in name for ch in "{[]:"):
                    raise ValueError(f"Unsupported inline `on:` event entry: {item!r}")
                events[name] = set()
            return events
        if any(ch in on_value for ch in "{[]:"):
            raise ValueError(f"Unsupported inline `on:` mapping: {on_value!r}")
        return {_unquote(on_value): set()}

    events = {}
    event_indent: int | None = None
    current_event: str | None = None
    option_indent: int | None = None
    for raw_line in lines[on_index + 1 :]:
        cleaned = _strip_yaml_comment(raw_line).rstrip()
        if not cleaned:
            continue
        indent = len(cleaned) - len(cleaned.lstrip(" "))
        if indent == 0:
            break
        stripped = cleaned[indent:]
        if event_indent is None:
            event_indent = indent
        if indent == event_indent:
            event_name, value = _split_mapping_line(stripped)
            if value not in EMPTY_YAML_VALUES:
                raise ValueError(
                    f"Unsupported inline configuration for `on.{event_name}`: {value!r}"
                )
            events[event_name] = set()
            current_event = event_name
            option_indent = None
            continue
        if current_event is None or indent < event_indent:
            raise ValueError(f"Unexpected indentation in `on:` block: {raw_line!r}")
        if option_indent is None:
            option_indent = indent
        elif indent < option_indent:
            raise ValueError(f"Unexpected indentation in `on.{current_event}`: {raw_line!r}")
        if indent == option_indent:
            option_name, _ = _split_mapping_line(stripped)
            events[current_event].add(option_name)
    return events


class PublicContainerDiskReferenceTests(unittest.TestCase):
    def test_tracked_files_do_not_reference_private_containerdisk_repositories(self) -> None:
        tracked_files = (
            subprocess.run(
                ["git", "ls-files", "-z"],
                cwd=ROOT,
                check=True,
                capture_output=True,
            )
            .stdout.decode()
            .split("\0")
        )
        violations = []
        for relative_path in tracked_files:
            if not relative_path:
                continue
            path = ROOT / relative_path
            if not path.is_file():
                continue
            try:
                text = path.read_text()
            except UnicodeDecodeError:
                continue
            for repository in PRIVATE_REPOSITORIES:
                if repository in text:
                    violations.append(f"{relative_path}: {repository}")
        self.assertEqual(
            violations,
            [],
            "Private containerDisk references remain:\n" + "\n".join(violations),
        )

    def test_workflow_covers_every_tracked_file_and_gates_every_pr(self) -> None:
        workflow_text = WORKFLOW_PATH.read_text()
        active_lines = "\n".join(_strip_yaml_comment(line) for line in workflow_text.splitlines())
        self.assertIn("tests.test_public_containerdisk_refs", active_lines)

        events = _workflow_event_filters(workflow_text)
        self.assertIn(
            "pull_request",
            events,
            f"{WORKFLOW_NAME} must trigger on pull_request",
        )
        for event in ("pull_request", "push"):
            if event not in events:
                continue
            disallowed = sorted(events[event] & PATH_FILTER_KEYS)
            self.assertEqual(
                disallowed,
                [],
                f"{WORKFLOW_NAME} on.{event} sets {disallowed}; because this test scans "
                "every tracked file, path filters silently skip violations.",
            )

        ci_areas = json.loads(CI_AREAS_PATH.read_text())
        mapped_areas = sorted(
            name
            for name, area in ci_areas.get("areas", {}).items()
            if WORKFLOW_NAME in area.get("workflows", [])
        )
        self.assertEqual(
            mapped_areas,
            [],
            f"{WORKFLOW_NAME} must stay unmapped in .github/ci-areas.json so ci-gate "
            f"waits for it on every PR (found in areas: {mapped_areas}).",
        )
        self.assertNotIn(
            WORKFLOW_NAME,
            ci_areas.get("narrow", {}),
            f"{WORKFLOW_NAME} must not be narrowed in .github/ci-areas.json.",
        )

    def test_workflow_trigger_parser_detects_path_filters(self) -> None:
        self.assertEqual(
            _workflow_event_filters(
                "name: Guard\non:\n  # paths: ignored in comments\n  pull_request:\npermissions:\n  contents: read\n"
            ),
            {"pull_request": set()},
        )
        self.assertEqual(
            _workflow_event_filters(
                "on:\n  pull_request:\n    types: [opened, synchronize]\n  push:\n    branches:\n      - main\n"
            ),
            {"pull_request": {"types"}, "push": {"branches"}},
        )
        self.assertEqual(
            _workflow_event_filters('on:\n  pull_request:\n    paths:\n      - "docs/**"\n'),
            {"pull_request": {"paths"}},
        )
        self.assertEqual(
            _workflow_event_filters(
                'on:\n  pull_request:\n    "paths-ignore":\n      - "README.md"\n'
            ),
            {"pull_request": {"paths-ignore"}},
        )
        self.assertEqual(
            _workflow_event_filters("on: [pull_request, workflow_dispatch]\n"),
            {"pull_request": set(), "workflow_dispatch": set()},
        )
        for inline in (
            'on:\n  pull_request: {paths: ["docs/**"]}\n',
            'on: {pull_request: {paths: ["docs/**"]}}\n',
        ):
            with self.assertRaises(ValueError, msg=inline):
                _workflow_event_filters(inline)


if __name__ == "__main__":
    unittest.main()
