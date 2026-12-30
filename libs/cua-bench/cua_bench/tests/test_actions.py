import pytest
from cua_bench.actions import (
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

    @pytest.mark.parametrize(
        "action",
        [
            snake_case_to_action("click(0.5, 0.5)"),
            snake_case_to_action("right_click(1, 2.25)"),
            snake_case_to_action("double_click(0.75, 20)"),
            snake_case_to_action("middle_click(0.125, 0.25)"),
            snake_case_to_action("move_to(0.000001, 2)"),  # repr uses scientific notation
            snake_case_to_action("drag(1, 0.5, 2.25, 3)"),
            dict_to_action({"type": "scroll", "direction": "up", "x": 12.5, "y": 4}),
        ],
    )
    def test_fractional_pointer_actions_survive_step_traces(self, action):
        # Environment.step records repr(action) both before and after execution.
        recorded = repr(action)
        assert repr(repr_to_action(recorded)) == recorded
        assert parse_action_string(recorded) == action

    @pytest.mark.parametrize("value", ["0.5.2", "0.5 + 1", "nan", "inf", "1e999"])
    def test_invalid_coordinate_repr_is_rejected(self, value):
        with pytest.raises(ValueError):
            repr_to_action(f"ClickAction(x={value}, y=2)")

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


if __name__ == "__main__":
    pytest.main([__file__])
