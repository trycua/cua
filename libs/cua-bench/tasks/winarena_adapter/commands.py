"""Commands of the task files as command lines for the VM."""

import subprocess
from typing import List, Union


def command_line(command: Union[str, List[str]]) -> str:
    """``command`` as one line; a list is quoted as Windows expects its arguments.

    WAA passes lists to ``subprocess.Popen``, which does the same. Joined with
    spaces, ``["python", "-c", "import x; ..."]`` would run ``import`` alone.
    """
    return command if isinstance(command, str) else subprocess.list2cmdline(command)
