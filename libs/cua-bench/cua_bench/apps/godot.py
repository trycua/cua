"""Godot game engine app definition."""

from __future__ import annotations

import asyncio
import re
from typing import TYPE_CHECKING, Optional

from ._download import posix_install, run_install, windows_install
from ._shell import posix_path, windows_arg
from .registry import App, install, launch, uninstall

if TYPE_CHECKING:
    from .registry import BoundApp

#: SHA-256 of each supported release file, checked against the release's
#: SHA512-SUMS.txt when it was pinned.
_SHA256 = {
    "Godot_v4.2.1-stable_linux.x86_64.zip": (
        "86311a9e75b7445eb4215312e604df1f69c72d4641af3e67049e30356ae37660"
    ),
    "Godot_v4.2.1-stable_mono_linux_x86_64.zip": (
        "9180ba6f67a516f49d234c1c4c39f52bf650edf417a2c90456f5ce458f9f1041"
    ),
    "Godot_v4.2.1-stable_win64.exe.zip": (
        "0c8747dd63c3918ee6131b4f4caa7ea5ddaaf15257babc4efea08e638b315e15"
    ),
    "Godot_v4.2.1-stable_mono_win64.zip": (
        "bb7fe26801cc57b632c5b0b911959393413aed9c016db96ff8bdf3731123f9d0"
    ),
    "Godot_v4.2.1-stable_macos.universal.zip": (
        "7426f9ea843643ad51776a456d918604123104cfc2b4ba71c9ac6ac55a4b7d75"
    ),
    "Godot_v4.2.1-stable_mono_macos.universal.zip": (
        "b0b4924f715cdf6b1cdabd97f3509cf4252a5f5226c537740d6e109e92c141ce"
    ),
}


def _release(version: str, variant: str, sha256: Optional[str]) -> tuple[str, str]:
    """The URL and SHA-256 of a release zip; other versions need ``sha256``."""
    if not re.fullmatch(r"[0-9]+(\.[0-9]+)+", version):
        raise ValueError(f"invalid Godot version {version!r}")
    name = f"Godot_v{version}-stable_{variant}.zip"
    digest = sha256 or _SHA256.get(name)
    if digest is None:
        raise ValueError(f"no pinned SHA-256 for {name}: pass sha256= to install it")
    url = f"https://github.com/godotengine/godot/releases/download/{version}-stable/{name}"
    return url, digest.lower()


class Godot(App):
    """Godot game engine.

    A free and open-source game engine for 2D and 3D game development.

    Install options:
        - version: Godot version (default "4.2.1")
        - with_shortcut: Create a desktop alias on macOS (default True). Linux and
          Windows always get the name "Godot" on the desktop: launch starts that
        - mono: Install Mono/.NET version (default False)
        - sha256: SHA-256 of the release zip; required for a version that is
          not pinned here

    Launch options:
        - project_path: Path to project directory
        - editor: Open in editor mode (default True)
        - scene: Specific scene to open
        - headless: Run in headless mode (default False)
    """

    name = "godot"
    description = "Godot game engine for 2D and 3D game development"

    # =========================================================================
    # Linux
    # =========================================================================

    @install("linux")
    async def install_linux(
        self: "BoundApp",
        *,
        with_shortcut: bool = True,
        version: str = "4.2.1",
        mono: bool = False,
        sha256: Optional[str] = None,
    ) -> None:
        """Install Godot on Linux."""
        variant = "mono_linux_x86_64" if mono else "linux.x86_64"
        filename = f"Godot_v{version}-stable_{variant}"
        if mono:  # a directory: the program needs the GodotSharp next to it
            filename += f"/Godot_v{version}-stable_mono_linux.x86_64"
        url, digest = _release(version, variant, sha256)
        await run_install(
            self.session,
            posix_install(
                url,
                digest,
                'mkdir -p "$HOME/Desktop"\n'
                'unzip -oq "$file" -d "$HOME/Desktop"\n'
                f'chmod +x "$HOME/Desktop/{filename}"\n'
                f'ln -sf "$HOME/Desktop/{filename}" "$HOME/Desktop/Godot"',
            ),
            "Godot",
        )

    @launch("linux")
    async def launch_linux(
        self: "BoundApp",
        *,
        project_path: Optional[str] = None,
        editor: bool = True,
        scene: Optional[str] = None,
        headless: bool = False,
    ) -> None:
        """Launch Godot on Linux."""
        cmd = "~/Desktop/Godot"

        if headless:
            cmd += " --headless"
        if editor:
            cmd += " --editor"
        if project_path:
            cmd += f" --path {posix_path(project_path)}"
        if scene:
            cmd += f" {posix_path(scene)}"

        await self.session.run_command(f"{cmd} &", check=False)
        await asyncio.sleep(3)  # Wait for Godot to start

    @uninstall("linux")
    async def uninstall_linux(self: "BoundApp", **kwargs) -> None:
        """Uninstall Godot from Linux."""
        await self.session.run_command(
            "rm -rf ~/Desktop/Godot ~/Desktop/Godot_v*",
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
        version: str = "4.2.1",
        mono: bool = False,
        sha256: Optional[str] = None,
    ) -> None:
        """Install Godot on Windows."""
        variant = "mono_win64" if mono else "win64.exe"
        url, digest = _release(version, variant, sha256)
        name = f"Godot_v{version}-stable_{variant}"
        # The mono program stays in its directory, next to the GodotSharp it needs.
        rename = (
            f"  Rename-Item \"$desktop\\{name}\\{name}.exe\" 'Godot.exe'\n"
            f"  Rename-Item \"$desktop\\{name}\" 'Godot'"
            if mono
            else f"  Rename-Item \"$desktop\\{name}\" 'Godot.exe'"
        )
        await run_install(
            self.session,
            windows_install(
                url,
                digest,
                "  $desktop = Join-Path $env:USERPROFILE 'Desktop'\n"
                "  Expand-Archive -LiteralPath $file -DestinationPath $desktop -Force\n"
                # An earlier install has the names that launch looks for.
                '  if (Test-Path "$desktop\\Godot\\Godot.exe") {\n'
                '    Remove-Item "$desktop\\Godot" -Recurse -Force\n'
                "  }\n"
                '  if (Test-Path "$desktop\\Godot.exe") {\n'
                '    Remove-Item "$desktop\\Godot.exe" -Force\n'
                "  }\n" + rename,
            ),
            "Godot",
        )

    @launch("windows")
    async def launch_windows(
        self: "BoundApp",
        *,
        project_path: Optional[str] = None,
        editor: bool = True,
        scene: Optional[str] = None,
        headless: bool = False,
    ) -> None:
        """Launch Godot on Windows."""
        args = ""

        if headless:
            args += " --headless"
        if editor:
            args += " --editor"
        if project_path:
            args += f" --path {windows_arg(project_path)}"
        if scene:
            args += f" {windows_arg(scene)}"

        # `start` takes its first quoted argument as the window title.
        mono, standard = (
            f'"%USERPROFILE%\\Desktop\\{program}"' for program in ("Godot\\Godot.exe", "Godot.exe")
        )
        await self.session.run_command(
            f'if exist {mono} (start "" /B {mono}{args}) else (start "" /B {standard}{args})',
            check=False,
        )
        await asyncio.sleep(3)

    @uninstall("windows")
    async def uninstall_windows(self: "BoundApp", **kwargs) -> None:
        """Uninstall Godot from Windows."""
        await self.session.run_command(
            'del "%USERPROFILE%\\Desktop\\Godot*.exe" & '
            'if exist "%USERPROFILE%\\Desktop\\Godot\\Godot.exe" '
            'rmdir /S /Q "%USERPROFILE%\\Desktop\\Godot"',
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
        version: str = "4.2.1",
        mono: bool = False,
        sha256: Optional[str] = None,
    ) -> None:
        """Install Godot on macOS."""
        variant = "mono_macos.universal" if mono else "macos.universal"
        url, digest = _release(version, variant, sha256)
        unpack = 'unzip -oq "$file" -d "$HOME/Desktop"'
        if mono:
            unpack += (
                '\nrm -rf "$HOME/Desktop/Godot.app"\n'
                'mv "$HOME/Desktop/Godot_mono.app" "$HOME/Desktop/Godot.app"'
            )
        await run_install(
            self.session,
            posix_install(url, digest, unpack),
            "Godot",
        )

        if with_shortcut:
            # Create alias
            await self.session.run_command(
                "ln -sfn ~/Desktop/Godot.app ~/Desktop/Godot",
                check=False,
            )

    @launch("macos")
    async def launch_macos(
        self: "BoundApp",
        *,
        project_path: Optional[str] = None,
        editor: bool = True,
        scene: Optional[str] = None,
        headless: bool = False,
    ) -> None:
        """Launch Godot on macOS."""
        cmd = "open -a ~/Desktop/Godot.app --args"

        if headless:
            cmd += " --headless"
        if editor:
            cmd += " --editor"
        if project_path:
            cmd += f" --path {posix_path(project_path)}"
        if scene:
            cmd += f" {posix_path(scene)}"

        await self.session.run_command(cmd, check=False)
        await asyncio.sleep(3)

    @uninstall("macos")
    async def uninstall_macos(self: "BoundApp", **kwargs) -> None:
        """Uninstall Godot from macOS."""
        await self.session.run_command(
            "rm -rf ~/Desktop/Godot.app ~/Desktop/Godot",
            check=False,
        )
