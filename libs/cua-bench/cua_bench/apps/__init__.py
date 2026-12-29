"""App Registry for cua-bench.

A decorator-based API for registering platform-specific app installers and launchers.
Makes it easy for contributors to add support for new applications.

Example - Defining an app:

    # cua_bench/apps/godot.py
    from cua_bench.apps import App, install, launch
    from cua_bench.apps._download import posix_install, run_install
    from cua_bench.apps._shell import posix_path

    class Godot(App):
        name = "godot"
        description = "Godot game engine"

        @install("linux")
        async def install_linux(self, *, with_shortcut=True):
            # Pin the SHA-256 of everything an installer downloads: the file is
            # verified before the last argument (sh code) sees it as $file.
            await run_install(
                self.session,
                posix_install(GODOT_URL, GODOT_SHA256, 'unzip -oq "$file" -d "$HOME/Desktop"'),
                "Godot",
            )
            if with_shortcut:
                await self.session.run_command(
                    "ln -sf ~/Desktop/Godot_v*_linux.x86_64 ~/Desktop/Godot"
                )

        @launch("linux")
        async def launch_editor(self, *, project_path=None):
            cmd = "~/Desktop/Godot"
            if project_path:
                cmd += f" --editor --path {posix_path(project_path)}"
            await self.session.run_command(f"{cmd} &")

Example - Using in a task:

    @cb.setup_task(split="train")
    async def start(task_cfg: cb.Task, session: cb.DesktopSession):
        # Install app (auto-selects platform)
        await session.install_app("godot", with_shortcut=True)

        # Launch app
        await session.launch_app("godot", project_path="~/project")
"""

# macOS first-party apps (use osascript for getters)
# Import app modules to trigger auto-registration via AppMeta metaclass
from . import adobe_photoshop  # noqa: F401
from . import calendar  # noqa: F401
from . import godot  # noqa: F401
from . import kicad  # noqa: F401
from . import notes  # noqa: F401
from . import openshot  # noqa: F401
from . import reminders  # noqa: F401
from . import unity  # noqa: F401
from .registry import (
    App,
    AppRegistry,
    get_app,
    install,
    launch,
    list_apps,
    uninstall,
)

__all__ = [
    "App",
    "install",
    "launch",
    "uninstall",
    "get_app",
    "list_apps",
    "AppRegistry",
]
