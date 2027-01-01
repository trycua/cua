import pytest
from cua_bench.actions import (
    action_to_dict,
    dict_to_action,
    parse_action_string,
    repr_to_action,
    snake_case_to_action,
)
from cua_bench.types import (
    ClickAction,
    DoneAction,
    DoubleClickAction,
    DragAction,
    HotkeyAction,
    KeyAction,
    MiddleClickAction,
    MoveToAction,
    RightClickAction,
    ScrollAction,
    TypeAction,
    WaitAction,
)


class TestReprToAction:
    """Test suite for repr_to_action function with all action types."""

    def test_invalid_input_none(self):
        """Test with None input."""
        with pytest.raises(ValueError, match="action_repr must be a string"):
            repr_to_action(None)

    def test_invalid_input_non_string(self):
        """Test with non-string input."""
        with pytest.raises(ValueError, match="action_repr must be a string"):
            repr_to_action(123)

    def test_invalid_input_empty_string(self):
        """Test with empty string."""
        with pytest.raises(ValueError, match="Unknown action representation"):
            repr_to_action("")

    def test_invalid_input_malformed_string(self):
        """Test with malformed action string."""
        with pytest.raises(ValueError, match="Unknown action representation"):
            repr_to_action("NotAnAction")

    def test_invalid_input_unknown_action(self):
        """Test with unknown action type."""
        with pytest.raises(ValueError, match="Unknown action representation"):
            repr_to_action("UnknownAction(x=100)")

    def test_invalid_input_malformed_args(self):
        """Test with malformed arguments."""
        with pytest.raises(ValueError, match="Unknown action representation"):
            repr_to_action("ClickAction(invalid_args)")

    def test_invalid_input_missing_required_args(self):
        """Test with missing required arguments."""
        with pytest.raises(ValueError, match="Unknown action representation"):
            repr_to_action("ClickAction(x=100)")  # missing y

    def test_whitespace_handling(self):
        """Test that whitespace is properly handled."""
        action = ClickAction(x=50, y=75)
        action_repr = f"  {repr(action)}  "  # add whitespace
        parsed = repr_to_action(action_repr)

        assert isinstance(parsed, ClickAction)
        assert parsed.x == 50
        assert parsed.y == 75


@pytest.mark.parametrize(
    "text",
    [
        "line one\nline two\tindented\rreturn",
        r"C:\Users\agent\notes.txt",
        "both 'single' and \"double\" quotes",
        "a quoted parenthesis: ')', then more text",
        "Türkçe 日本語 🙂",
        "a null byte: \0",
    ],
)
def test_type_action_preserves_string_literals(text):
    action = TypeAction(text=text)
    assert repr_to_action(repr(action)) == action
    assert parse_action_string(repr(action)) == action
    assert snake_case_to_action(f"type({text!r})") == action


@pytest.mark.parametrize("key", ["'", '"', "\\", "]", ","])
def test_key_action_preserves_punctuation(key):
    action = KeyAction(key=key)
    assert repr_to_action(repr(action)) == action


@pytest.mark.parametrize("keys", [[], ["ctrl", ","], ["ctrl", "]"], ["ctrl", "\\"]])
def test_hotkey_action_preserves_string_list(keys):
    action = HotkeyAction(keys=keys)
    assert repr_to_action(repr(action)) == action


@pytest.mark.parametrize(
    "action",
    [
        "TypeAction(text='unterminated\")",
        "TypeAction(text='a', unexpected=True)",
        "TypeAction(text='first') TypeAction(text='second')",
        "type('unterminated\")",
        "type('first'); done()",
        "HotkeyAction(keys=[ctrl, 'c'])",
        "HotkeyAction(keys=['ctrl', 1])",
        r"TypeAction(text='\xZZ')",
    ],
)
def test_invalid_keyboard_literals_are_rejected(action):
    with pytest.raises(ValueError, match="Could not parse action string"):
        parse_action_string(action)


class TestReprRoundTrip:
    """Test that repr -> parse -> repr produces consistent results."""

    def test_all_actions_round_trip(self):
        """Test round-trip conversion for all action types."""
        actions = [
            ClickAction(x=100, y=200),
            RightClickAction(x=150, y=250),
            DoubleClickAction(x=75, y=125),
            MiddleClickAction(x=300, y=400),
            DragAction(from_x=10, from_y=20, to_x=30, to_y=40, duration=2.5),
            MoveToAction(x=200, y=300, duration=1.5),
            ScrollAction(direction="down", amount=150),
            TypeAction(text="Test string"),
            KeyAction(key="Enter"),
            HotkeyAction(keys=["ctrl", "c"]),
            DoneAction(),
            WaitAction(seconds=2.0),
        ]

        for original_action in actions:
            # Convert to string representation
            action_repr = repr(original_action)

            # Parse back to action
            parsed_action = repr_to_action(action_repr)

            # Verify it's the same type and has same attributes
            assert type(parsed_action) is type(original_action)
            assert repr(parsed_action) == repr(original_action)


class TestDictRoundTrip:
    """dict_to_action / action_to_dict round-trip and default-value fidelity."""

    ALL_ACTIONS = [
        ClickAction(x=10, y=20),
        RightClickAction(x=30, y=40),
        DoubleClickAction(x=50, y=60),
        MiddleClickAction(x=70, y=80),
        DragAction(from_x=0, from_y=0, to_x=100, to_y=100),
        DragAction(from_x=0, from_y=0, to_x=100, to_y=100, duration=2.5),
        MoveToAction(x=200, y=300),
        MoveToAction(x=200, y=300, duration=1.5),
        ScrollAction(),
        ScrollAction(direction="down", amount=5, x=100, y=200),
        TypeAction(text="hello"),
        KeyAction(key="enter"),
        HotkeyAction(keys=["ctrl", "c"]),
        WaitAction(),
        WaitAction(seconds=3.0),
        DoneAction(),
    ]

    @pytest.mark.parametrize("action", ALL_ACTIONS, ids=repr)
    def test_round_trip(self, action):
        recovered = dict_to_action(action_to_dict(action))
        assert type(recovered) is type(action)
        assert recovered == action

    def test_moveto_default_duration_matches_dataclass(self):
        """dict_to_action must use the same default duration as MoveToAction."""
        from_dict = dict_to_action({"type": "MoveToAction", "x": 1, "y": 2})
        from_ctor = MoveToAction(x=1, y=2)
        assert from_dict.duration == from_ctor.duration

    def test_drag_default_duration_matches_dataclass(self):
        from_dict = dict_to_action(
            {"type": "DragAction", "from_x": 0, "from_y": 0, "to_x": 1, "to_y": 1}
        )
        from_ctor = DragAction(from_x=0, from_y=0, to_x=1, to_y=1)
        assert from_dict.duration == from_ctor.duration

    def test_wait_default_seconds_matches_dataclass(self):
        from_dict = dict_to_action({"type": "WaitAction"})
        from_ctor = WaitAction()
        assert from_dict.seconds == from_ctor.seconds


if __name__ == "__main__":
    pytest.main([__file__])
