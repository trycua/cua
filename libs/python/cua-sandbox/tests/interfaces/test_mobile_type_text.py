"""``Mobile.type_text`` types its text literally, whatever characters it holds."""

from __future__ import annotations

import os
import shlex
import shutil
import subprocess

import pytest
from cua_sandbox.interfaces.mobile import Mobile

TEXTS = [
    "hello",
    "hello world",
    "  two  spaces  ",
    "it's",
    "''",
    'say "hi"',
    "100%",
    "100% sure",
    "50%off",
    "%s",
    "%%s",
    "%s%s %s",
    "a%sb%dc",
    "% s",
    "a; b",
    "$(id)",
    "`id`",
    "$HOME ${HOME}",
    "a && b || c | d & e > f < g",
    "back\\slash \\n",
    "# not a comment",
    "* ? [a] {b,c} ~ !",
    "-d 0",
    "line one\nline two\n",
    "tab\there",
    "caf\u00e9",
]


class FakeTransport:
    def __init__(self) -> None:
        self.commands: list[str] = []

    async def send(self, action: str, **params: str) -> None:
        assert action == "shell"
        self.commands.append(params["command"])


def android_input_text(argument: str) -> str:
    """What ``input text`` types: InputShellCommand.sendText in AOSP."""
    buffer = list(argument)
    escape = False
    i = 0
    while i < len(buffer):
        if escape:
            escape = False
            if buffer[i] == "s":
                buffer[i] = " "
                i -= 1
                del buffer[i]
        if buffer[i] == "%":
            escape = True
        i += 1
    return "".join(buffer)


async def command_for(text: str) -> str:
    transport = FakeTransport()
    await Mobile(transport).type_text(text)
    [command] = transport.commands
    return command


@pytest.mark.parametrize("text", TEXTS)
async def test_the_text_is_typed_literally(text):
    words = shlex.split(await command_for(text))
    typed = ""
    while words:
        assert words[:2] == ["input", "text"]
        typed += android_input_text(words[2])
        assert words[3:4] in ([], ["&&"])
        words = words[4:]
    assert typed == text


@pytest.mark.skipif(os.name != "posix" or not shutil.which("sh"), reason="no POSIX shell")
@pytest.mark.parametrize("text", TEXTS)
async def test_a_shell_runs_only_input_text(text):
    """A real shell passes each argument on unchanged and expands nothing."""
    recorder = 'input() { printf \'%s\\0\' "$#" "$@"; }\n'
    result = subprocess.run(
        ["sh", "-c", recorder + await command_for(text)], capture_output=True, check=True
    )
    fields = result.stdout.decode().split("\0")[:-1]
    assert fields[0::3] == ["2"] * (len(fields) // 3)
    assert fields[1::3] == ["text"] * (len(fields) // 3)
    assert "".join(map(android_input_text, fields[2::3])) == text
    assert result.stderr == b""


async def test_the_commands():
    assert await command_for("hello world") == "input text hello%sworld"
    assert await command_for("it's") == """input text 'it'"'"'s'"""
    assert await command_for("a%sb") == "input text a% && input text sb"


async def test_empty_text_sends_nothing():
    transport = FakeTransport()
    await Mobile(transport).type_text("")
    assert transport.commands == []


async def test_a_null_character_is_refused():
    transport = FakeTransport()
    with pytest.raises(ValueError, match="null character"):
        await Mobile(transport).type_text("a\0b")
    assert transport.commands == []
