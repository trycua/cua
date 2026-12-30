"""Tests for the converters of external data that need no extra packages."""

from __future__ import annotations

import json
import sys
from types import SimpleNamespace

import pytest
from cua_bench_s1.datagen import androidcontrol, vizdoom_gym
from cua_bench_s1.datagen.androidcontrol import A11yNode, UnmappedStep, parse_forest
from cua_bench_s1.datagen.gui360 import convert_episode
from cua_bench_s1.datagen.vizdoom_gym import _pick_target


def _label(name: str, x: float, width: float = 10) -> SimpleNamespace:
    return SimpleNamespace(object_name=name, x=x, width=width)


def test_pick_target_is_the_hostile_nearest_the_crosshair_not_the_leftmost():
    labels = [
        _label("Demon", 5),
        _label("DoomPlayer", 155),
        _label("Demon", 170),
        _label("Demon", 300),
    ]
    assert _pick_target(labels, ("Demon",), 160.0) == 175.0
    assert _pick_target([_label("DoomPlayer", 155)], ("Demon",), 160.0) is None


class _FakeDoom:
    """A game whose episodes last ``length`` frames, each showing ``labels``."""

    def __init__(self, length: int, *labels: SimpleNamespace) -> None:
        self.length = length
        self.labels = list(labels)

    def __getattr__(self, name):  # the setters, init, close, ...
        return lambda *args: None

    def get_available_buttons(self):
        names = ("MOVE_LEFT", "MOVE_RIGHT", "TURN_LEFT", "TURN_RIGHT", "ATTACK")
        return [SimpleNamespace(name=name) for name in names]

    def get_screen_width(self):
        return 320

    def new_episode(self):
        self.frame = 0

    def is_episode_finished(self):
        return self.frame >= self.length

    def get_state(self):
        return SimpleNamespace(
            labels=self.labels,
            screen_buffer=SimpleNamespace(shape=(240, 320, 3)),
            game_variables=[],
        )

    def make_action(self, action):
        self.frame += 1


def _use_doom(monkeypatch, game: _FakeDoom) -> None:
    fake = SimpleNamespace(
        DoomGame=lambda: game,
        scenarios_path="scenarios",
        ScreenFormat=SimpleNamespace(RGB24=0),
    )
    monkeypatch.setitem(sys.modules, "vizdoom", fake)
    monkeypatch.setattr(vizdoom_gym, "_save_png", lambda rgb, path: None)


@pytest.mark.parametrize(
    ("scenario", "enemies", "debris"),
    [
        ("basic", ["Cacodemon"], ["BulletPuff", "Blood", "DeadCacodemon"]),
        (
            "defend_the_center",
            ["Demon", "MarineChainsawVzd"],
            ["BulletPuff", "Blood", "DeadDemon", "DeadMarineChainsawVzd"],
        ),
    ],
)
def test_only_a_living_enemy_is_a_target(monkeypatch, tmp_path, scenario, enemies, debris):
    """The labels buffer also names bullet puffs, blood and corpses. One in the
    crosshair made ATTACK the gold answer with nothing there to shoot at."""
    in_crosshair = [_label(name, 155) for name in debris]

    def gold(*labels):
        _use_doom(monkeypatch, _FakeDoom(1, *labels))
        tasks = vizdoom_gym.run_episodes(
            scenario, n_episodes=1, max_frames_per_episode=1, out_dir=tmp_path
        )
        return [t.provenance["gold_button"] for t in tasks]

    right = vizdoom_gym.SCENARIOS[scenario]["right"]
    for enemy in enemies:
        assert gold(*in_crosshair, _label(enemy, 280)) == [right]
        assert gold(_label(enemy, 155)) == ["ATTACK"]
    assert gold(*in_crosshair) == []


def test_run_episodes_samples_every_episode_up_to_the_frame_limit(monkeypatch, tmp_path):
    _use_doom(monkeypatch, _FakeDoom(10, _label("Cacodemon", 155)))
    tasks = vizdoom_gym.run_episodes(
        "basic", n_episodes=3, max_frames_per_episode=2, out_dir=tmp_path
    )
    assert [t.provenance["episode_idx"] for t in tasks] == [0, 0, 1, 1, 2, 2]


def _episode(path, **overrides):
    record = {
        "execution_id": "excel_1_2",
        "app_domain": "excel",
        "request": "Save the file",
        "step_id": 1,
        "step": {
            "action": {"function": "click", "control_label": "1"},
            "control_infos": {
                "uia_controls_info": [
                    {
                        "label": 1,
                        "control_type": "Button",
                        "control_text": "Save",
                        "control_rect": [0, 0, 10, 10],
                    },
                ]
            },
            "screenshot_clean": "success/excel_1_2/action_step1.png",
        },
    }
    record["step"]["screenshot_clean"] = overrides.pop(
        "screenshot_clean", record["step"]["screenshot_clean"]
    )
    path.write_text(json.dumps({**record, **overrides}) + "\n", encoding="utf-8")
    return path


@pytest.fixture
def dataset(tmp_path):
    shots = tmp_path / "images" / "excel" / "in_app" / "success" / "excel_1_2"
    shots.mkdir(parents=True)
    (shots / "action_step1.png").write_bytes(b"screenshot")
    (tmp_path / "secret").write_bytes(b"secret")
    return tmp_path


def _convert(dataset, **overrides):
    out_dir = dataset / "nested" / "out"
    # Makes "out/gui360_x/../../escaped" resolvable, as an earlier run could.
    (out_dir / "gui360_x").mkdir(parents=True)
    return convert_episode(
        _episode(dataset / "episode.jsonl", **overrides),
        images_root=dataset / "images",
        out_dir=out_dir,
    )


def test_gui360_copies_the_screenshot_a_record_names(dataset):
    (task,) = _convert(dataset)
    copied = dataset / "nested" / "out" / "gui360_excel_1_2_1.png"
    assert task.screenshot == str(copied)
    assert copied.read_bytes() == b"screenshot"


def test_gui360_never_reads_outside_the_images_root(dataset):
    outside = dataset / "secret"
    for overrides in (
        {"screenshot_clean": f"success/{outside}"},
        {"screenshot_clean": "success/../../../../secret"},
        {"app_domain": "../..", "screenshot_clean": "../../secret"},
    ):
        case = dataset / f"case_{len(list(dataset.glob('case_*')))}"
        case.mkdir()
        tasks = convert_episode(
            _episode(case / "episode.jsonl", **overrides),
            images_root=dataset / "images",
            out_dir=case / "out",
        )
        assert tasks == []
        assert not (case / "out").exists()


def test_gui360_never_writes_outside_the_output_directory(dataset):
    assert _convert(dataset, execution_id="x/../../escaped") == []
    assert not list(dataset.glob("nested/escaped*"))


def _varint(value: int) -> bytes:
    value &= (1 << 64) - 1
    out = bytearray()
    while value > 0x7F:
        out.append(value & 0x7F | 0x80)
        value >>= 7
    return bytes(out + bytes([value]))


def _field(number: int, value: int | bytes) -> bytes:
    if isinstance(value, int):
        return _varint(number << 3) + _varint(value)
    return _varint(number << 3 | 2) + _varint(len(value)) + value


def _forest(*nodes: bytes) -> bytes:
    tree = b"".join(_field(1, node) for node in nodes)
    return _field(1, _field(11, tree))


def _node(unique_id: int, *bounds: int) -> bytes:
    rect = b"".join(_field(i, edge) for i, edge in enumerate(bounds, 1))
    return _field(1, unique_id) + _field(2, rect) + _field(7, b"a label") + _field(23, 1)


def test_android_bounds_left_of_the_screen_are_negative():
    (node,) = parse_forest(_forest(_node(1, -20, -5, 100, 50)))
    assert (node.left, node.top, node.right, node.bottom) == (-20, -5, 100, 50)
    assert (node.w, node.h) == (120, 55)


def test_android_forest_cut_anywhere_keeps_only_complete_nodes():
    whole = _forest(_node(1, 1, 2, 3, 4), _node(2, 5, 6, 7, 8))
    nodes = parse_forest(whole)
    assert [node.unique_id for node in nodes] == [1, 2]
    for length in range(len(whole)):
        kept = parse_forest(whole[:length])
        assert kept == nodes[: len(kept)]
        assert len(kept) < 2
    assert parse_forest(whole[:-1]) == nodes[:1]


def _android_node(unique_id: int, box: tuple[int, int, int, int], **flags) -> A11yNode:
    left, top, right, bottom = box
    names = ("checkable", "checked", "clickable", "editable", "focused", "scrollable")
    return A11yNode(
        unique_id=unique_id,
        left=left,
        top=top,
        right=right,
        bottom=bottom,
        class_name="android.view.View",
        content_description="",
        hint_text="",
        text=f"node {unique_id}",
        view_id_resource_name="",
        is_enabled=True,
        is_visible_to_user=True,
        **{f"is_{name}": flags.get(name, False) for name in names},
    )


def _convert_android(monkeypatch, tmp_path, nodes, action):
    monkeypatch.setattr(androidcontrol, "parse_forest", lambda raw: nodes)
    task = androidcontrol.convert_step(
        episode_id=1,
        step_idx=0,
        goal="",
        step_instruction="",
        screenshot_png=b"",
        forest_raw=b"",
        action=action,
        out_dir=tmp_path,
        modality_available=("text",),
    )
    (gold,) = [eid for eid, wanted in task.expected.items() if wanted != "skip"]
    labels = {element["id"]: element["label"] for element in task.elements}
    return labels[gold], task.expected[gold], set(labels.values())


SCREEN = (0, 0, 1000, 2000)


def test_android_scroll_targets_the_largest_scrollable_node(monkeypatch, tmp_path):
    page = _android_node(1, SCREEN, scrollable=True)
    text_box = _android_node(2, (0, 0, 1000, 100), scrollable=True, editable=True)

    target, action, _ = _convert_android(
        monkeypatch, tmp_path, [page, text_box], {"action_type": "scroll", "direction": "down"}
    )

    assert (target, action) == ("node 1", "scroll")


def test_android_click_never_targets_a_node_that_only_scrolls(monkeypatch, tmp_path):
    nodes = [_android_node(1, SCREEN, scrollable=True), _android_node(2, (0, 0, 100, 100), clickable=True)]

    target, action, labels = _convert_android(
        monkeypatch, tmp_path, nodes, {"action_type": "click", "x": 50, "y": 50}
    )
    assert (target, action, labels) == ("node 2", "click", {"node 2"})
    with pytest.raises(UnmappedStep):
        _convert_android(
            monkeypatch, tmp_path, nodes, {"action_type": "click", "x": 500, "y": 500}
        )


def test_android_click_snaps_to_the_nearest_edge(monkeypatch, tmp_path):
    """The snap distance is to the bounding box, so it is the same for wide nodes."""
    nodes = [_android_node(1, (0, 0, 1000, 100), clickable=True)]

    target, _, _ = _convert_android(
        monkeypatch, tmp_path, nodes, {"action_type": "click", "x": 500, "y": 110}
    )
    assert target == "node 1"
    with pytest.raises(UnmappedStep):
        _convert_android(
            monkeypatch, tmp_path, nodes, {"action_type": "click", "x": 500, "y": 130}
        )
