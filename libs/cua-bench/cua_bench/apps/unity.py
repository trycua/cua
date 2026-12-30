"""Unity game engine app definition."""

from __future__ import annotations

import asyncio
import shlex
from typing import TYPE_CHECKING, Any, Optional

from ._download import posix_install, run_install, windows_install
from ._shell import posix_path, windows_arg
from .registry import App, install, launch, uninstall

if TYPE_CHECKING:
    from .registry import BoundApp

_HUB_VERSION = "4.0.4"
_HUB_CDN = f"https://public-cdn.cloud.unity3d.com/hub/prod/{_HUB_VERSION}"

#: Unity Hub installers and their SHA-256, checked against the SHA-512 in
#: Unity's latest.yml / latest-mac.yml when they were pinned.
_HUB_WINDOWS = {
    "x64": (
        f"{_HUB_CDN}/UnityHubSetup-{_HUB_VERSION}-x64-msix-converter.exe",
        "9ffe38308384af0e91968cabef4057b7830fc12b1ac557d4282d2f392e67faf4",
    ),
    "arm64": (
        f"{_HUB_CDN}/UnityHubSetup-{_HUB_VERSION}-arm64-msix-converter.exe",
        "fb85ef85f05247c03fa5fd5066e56db218409aaba4ebc5b76758d10f7d868f42",
    ),
}
_HUB_MACOS = {
    "x64": (
        f"{_HUB_CDN}/UnityHubSetup-{_HUB_VERSION}-x64.dmg",
        "4206d81d65f2797d44a32394856d351b57ceee42ec5d9b8011317b2c0dead84a",
    ),
    "arm64": (
        f"{_HUB_CDN}/UnityHubSetup-{_HUB_VERSION}-arm64.dmg",
        "b887609f33e7a055476c4691dab5d340b6108aea0798f8707ee9284f7a1b7906",
    ),
}

#: The key that signs Unity's apt repository
#: (fingerprint A08CA7CD4D006A4128EC2850BE3E6EA534E8243F).
_APT_KEY_URL = "https://hub.unity3d.com/linux/keys/public"
_APT_KEY_SHA256 = "50b6488eb573a02a96f897482fd190e965eaf58c60b7053aec31ab54bc63b726"


async def _arch(session: Any, command: str) -> str:
    """``arm64`` or ``x64``, from the machine name ``command`` prints."""
    result = await session.run_command(command, check=False)
    return "arm64" if "arm64" in result.get("stdout", "").lower() else "x64"


class Unity(App):
    """Unity game engine.

    A cross-platform game engine for 2D, 3D, VR, and AR development.

    Install options:
        - version: Unity version (default "2022.3.0f1" LTS)
        - with_shortcut: Create desktop shortcut (default True)

    Launch options:
        - project_path: Path to project directory
        - create_project: Create new project at path (default False)
        - execute_method: Method to execute on launch
        - batch_mode: Run in batch mode (default False)
        - quit: Quit after execution (default False)
    """

    name = "unity"
    description = "Unity game engine for 2D, 3D, VR, and AR development"

    # =========================================================================
    # Linux
    # =========================================================================

    @install("linux")
    async def install_linux(
        self: "BoundApp",
        *,
        with_shortcut: bool = True,
        version: str = "2022.3.0f1",
    ) -> None:
        """Install Unity Hub on Linux.

        Unity is typically installed via Unity Hub which manages versions.
        """
        # apt checks every package against the repository's signature, so the
        # pinned key is what makes the install trusted.
        await run_install(
            self.session,
            posix_install(
                _APT_KEY_URL,
                _APT_KEY_SHA256,
                'sudo install -D -m 0644 "$file" /usr/share/keyrings/unityhub.asc\n'
                'echo "deb [signed-by=/usr/share/keyrings/unityhub.asc] '
                'https://hub.unity3d.com/linux/repos/deb stable main" | '
                "sudo tee /etc/apt/sources.list.d/unityhub.list >/dev/null\n"
                "sudo apt-get update\n"
                f"sudo apt-get install -y unityhub={_HUB_VERSION}",
            ),
            "Unity Hub",
        )

        if with_shortcut:
            await self.session.run_command(
                "mkdir -p ~/Desktop && "
                "cp /usr/share/applications/unityhub.desktop ~/Desktop/UnityHub.desktop && "
                "chmod +x ~/Desktop/UnityHub.desktop",
                check=False,
            )

    @launch("linux")
    async def launch_linux(
        self: "BoundApp",
        *,
        project_path: Optional[str] = None,
        create_project: bool = False,
        execute_method: Optional[str] = None,
        batch_mode: bool = False,
        quit: bool = False,
    ) -> None:
        """Launch Unity on Linux."""
        # Find Unity Editor (typically in ~/Unity/Hub/Editor/<version>/Editor/)
        cmd = "unityhub"

        # Either option takes the path of the project.
        option = "-createProject" if create_project else "-projectPath"
        if project_path:
            cmd = f"unity-editor {option} {posix_path(project_path)}"
            if batch_mode:
                cmd += " -batchmode"
            if quit:
                cmd += " -quit"
            if execute_method:
                cmd += f" -executeMethod {shlex.quote(execute_method)}"

        await self.session.run_command(f"{cmd} &", check=False)
        await asyncio.sleep(5)

    @uninstall("linux")
    async def uninstall_linux(self: "BoundApp", **kwargs) -> None:
        """Uninstall Unity from Linux."""
        await self.session.run_command(
            "sudo apt-get remove -y unityhub && rm -f ~/Desktop/UnityHub.desktop",
            check=False,
        )

    # =========================================================================
    # Windows
    # =========================================================================

    @install("windows")
    async def install_windows(
        self: "BoundApp",
        *,
        with_shortcut: bool = True,
        version: str = "2022.3.0f1",
    ) -> None:
        """Install Unity Hub on Windows."""
        url, digest = _HUB_WINDOWS[await _arch(self.session, "echo %PROCESSOR_ARCHITECTURE%")]
        await run_install(
            self.session,
            windows_install(
                url,
                digest,
                "  $setup = Start-Process -FilePath $file -ArgumentList '/S' -Wait -PassThru\n"
                "  if ($setup.ExitCode -ne 0) {\n"
                '    throw "the Unity Hub installer exited with $($setup.ExitCode)"\n'
                "  }",
            ),
            "Unity Hub",
        )

    @launch("windows")
    async def launch_windows(
        self: "BoundApp",
        *,
        project_path: Optional[str] = None,
        create_project: bool = False,
        execute_method: Optional[str] = None,
        batch_mode: bool = False,
        quit: bool = False,
    ) -> None:
        """Launch Unity on Windows."""
        # Either option takes the path of the project.
        option = "-createProject" if create_project else "-projectPath"
        if project_path:
            # Launch Unity Editor directly with project
            # Find Unity Editor path (default location)
            cmd = '"%ProgramFiles%\\Unity\\Hub\\Editor\\2022.3.0f1\\Editor\\Unity.exe"'
            cmd += f" {option} {windows_arg(project_path)}"
            if batch_mode:
                cmd += " -batchmode"
            if quit:
                cmd += " -quit"
            if execute_method:
                cmd += f" -executeMethod {windows_arg(execute_method)}"

            # `start` takes its first quoted argument as the window title.
            await self.session.run_command(f'start "" /B {cmd}', check=False)
        else:
            # Launch Unity Hub
            await self.session.run_command(
                'start "" "%ProgramFiles%\\Unity Hub\\Unity Hub.exe"',
                check=False,
            )

        await asyncio.sleep(5)

    @uninstall("windows")
    async def uninstall_windows(self: "BoundApp", **kwargs) -> None:
        """Uninstall Unity from Windows."""
        await self.session.run_command(
            "winget uninstall -e --id Unity.UnityHub",
            check=False,
        )

    # =========================================================================
    # macOS
    # =========================================================================

    @install("macos")
    async def install_macos(
        self: "BoundApp",
        *,
        with_shortcut: bool = True,
        version: str = "2022.3.0f1",
    ) -> None:
        """Install Unity Hub on macOS."""
        url, digest = _HUB_MACOS[await _arch(self.session, "uname -m")]
        await run_install(
            self.session,
            posix_install(
                url,
                digest,
                'mkdir "$work/mnt"\n'
                'hdiutil attach "$file" -readonly -nobrowse -mountpoint "$work/mnt"\n'
                'cp -R "$work/mnt/Unity Hub.app" /Applications/',
                cleanup='if [ -d "$work/mnt" ]; then '
                'hdiutil detach "$work/mnt" || true; rmdir "$work/mnt"; fi',
            ),
            "Unity Hub",
        )

        if with_shortcut:
            await self.session.run_command(
                'ln -sfn "/Applications/Unity Hub.app" ~/Desktop/UnityHub',
                check=False,
            )

    @launch("macos")
    async def launch_macos(
        self: "BoundApp",
        *,
        project_path: Optional[str] = None,
        create_project: bool = False,
        execute_method: Optional[str] = None,
        batch_mode: bool = False,
        quit: bool = False,
    ) -> None:
        """Launch Unity on macOS."""
        # Either option takes the path of the project.
        option = "-createProject" if create_project else "-projectPath"
        if project_path:
            # Launch Unity Editor with project
            cmd = 'open -a "/Applications/Unity/Hub/Editor/2022.3.0f1/Unity.app" --args'
            cmd += f" {option} {posix_path(project_path)}"
            if batch_mode:
                cmd += " -batchmode"
            if quit:
                cmd += " -quit"
            if execute_method:
                cmd += f" -executeMethod {shlex.quote(execute_method)}"

            await self.session.run_command(cmd, check=False)
        else:
            await self.session.run_command('open -a "Unity Hub"', check=False)

        await asyncio.sleep(5)

    @uninstall("macos")
    async def uninstall_macos(self: "BoundApp", **kwargs) -> None:
        """Uninstall Unity from macOS."""
        await self.session.run_command(
            'rm -rf "/Applications/Unity Hub.app" ~/Desktop/UnityHub',
            check=False,
        )
