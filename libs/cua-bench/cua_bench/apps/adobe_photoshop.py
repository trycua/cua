"""Adobe Photoshop app definition (via WINE on Linux)."""

from __future__ import annotations

import asyncio
import shlex
from typing import TYPE_CHECKING, Optional

from ._shell import posix_path, powershell, windows_start_newest
from .registry import App, install, launch, uninstall

if TYPE_CHECKING:
    from .registry import BoundApp

#: Below Program Files; the directory is named after the version.
_WINDOWS_PROGRAM = "Adobe\\Adobe Photoshop*\\Photoshop.exe"


class AdobePhotoshop(App):
    """Adobe Photoshop running via WINE.

    Supports Photoshop CS6 Portable (commonly used for WINE compatibility).

    Note: This requires a legitimate Photoshop installer/portable version.
    The installer expects the Photoshop files to be available or downloadable.

    Install options:
        - version: Photoshop version ("cs6", "cc2019", etc.) - default "cs6"
        - with_shortcut: Create desktop shortcut (default True)
        - wine_prefix: Custom WINE prefix (default "~/.wine-photoshop")

    Launch options:
        - file_path: Optional PSD file to open
        - wine_prefix: Custom WINE prefix if different from install
    """

    name = "adobe_photoshop"
    description = "Adobe Photoshop image editor (via WINE on Linux, native on Windows)"

    # =========================================================================
    # Linux (via WINE)
    # =========================================================================

    @install("linux")
    async def install_linux(
        self: "BoundApp",
        *,
        with_shortcut: bool = True,
        version: str = "cs6",
        wine_prefix: str = "~/.wine-photoshop",
    ) -> None:
        """Install Photoshop on Linux via WINE.

        This installs:
        1. WINE and dependencies
        2. Required Windows components via winetricks
        3. Photoshop CS6 Portable (user must provide installer or use portable)
        """
        prefix = posix_path(wine_prefix)

        # Install WINE and winetricks
        await self.session.run_command(
            "sudo dpkg --add-architecture i386 && "
            "sudo apt-get update && "
            "sudo apt-get install -y wine64 wine32 winetricks cabextract",
            check=False,
        )

        # Create dedicated WINE prefix for Photoshop
        await self.session.run_command(f"mkdir -p {prefix}", check=False)

        # Initialize 64-bit WINE prefix
        await self.session.run_command(
            f"WINEPREFIX={prefix} WINEARCH=win64 wineboot --init",
            check=False,
        )
        await asyncio.sleep(5)  # Wait for wineboot to complete

        # Install required dependencies via winetricks
        # Photoshop needs: vcrun2008, vcrun2010, vcrun2012, corefonts, msxml3/6
        deps = [
            "corefonts",
            "vcrun2008",
            "vcrun2010",
            "vcrun2012",
            "vcrun2013",
            "msxml3",
            "msxml6",
            "gdiplus",
            "atmlib",
        ]

        for dep in deps:
            await self.session.run_command(
                f"WINEPREFIX={prefix} winetricks -q {dep}",
                check=False,
            )
            await asyncio.sleep(2)

        # Set Windows version to Windows 10 for better compatibility
        await self.session.run_command(
            f"WINEPREFIX={prefix} winetricks -q win10",
            check=False,
        )

        # Create Photoshop directory
        photoshop_dir = posix_path(f"{wine_prefix}/drive_c/Program Files/Adobe/Photoshop")
        await self.session.run_command(f"mkdir -p {photoshop_dir}", check=False)

        # Download Photoshop CS6 Portable (using a common portable distribution)
        # Note: In production, this would point to a legitimate source
        # For now, we'll set up the structure and user can copy files manually
        await self.session.run_command(
            "echo 'Place Photoshop.exe and required files in this folder' > "
            f"{photoshop_dir}/README.txt",
            check=False,
        )

        # Try to download a portable version if available from a configured source
        # This is a placeholder - in real usage, point to your own hosted files
        portable_url = "https://example.com/photoshop-cs6-portable.zip"  # noqa: F841 Placeholder

        # Create launcher script
        launcher_script = f"""#!/bin/bash
export WINEPREFIX={prefix}
export WINEDEBUG=-all
cd {photoshop_dir}
wine64 Photoshop.exe "$@"
"""

        await self.session.run_command(
            "mkdir -p ~/Desktop ~/.local/share/applications && "
            f"printf %s {shlex.quote(launcher_script)} > ~/Desktop/photoshop.sh && "
            f"chmod +x ~/Desktop/photoshop.sh",
            check=False,
        )

        if with_shortcut:
            # Create .desktop file for proper desktop integration
            desktop_entry = """[Desktop Entry]
Name=Adobe Photoshop CS6
Comment=Image Editor (WINE)
Exec=sh -c "~/Desktop/photoshop.sh"
Type=Application
Categories=Graphics;2DGraphics;RasterGraphics;
Icon=photoshop
Terminal=false
"""
            await self.session.run_command(
                f"printf %s {shlex.quote(desktop_entry)} > ~/.local/share/applications/photoshop.desktop && "
                f"cp ~/.local/share/applications/photoshop.desktop ~/Desktop/",
                check=False,
            )

    @launch("linux")
    async def launch_linux(
        self: "BoundApp",
        *,
        file_path: Optional[str] = None,
        wine_prefix: str = "~/.wine-photoshop",
    ) -> None:
        """Launch Photoshop on Linux via WINE."""
        photoshop_dir = posix_path(f"{wine_prefix}/drive_c/Program Files/Adobe/Photoshop")

        cmd = (
            f"WINEPREFIX={posix_path(wine_prefix)} WINEDEBUG=-all "
            f"wine64 {photoshop_dir}/Photoshop.exe"
        )

        if file_path:
            # WINE has the Linux path on drive Z. The shell expands "~" only at the
            # start of a word, so the path gets its own.
            cmd = f'file={posix_path(file_path)}; {cmd} "Z:$file"'

        await self.session.run_command(f"{cmd} &", check=False)
        await asyncio.sleep(8)  # Photoshop takes longer to start via WINE

    @uninstall("linux")
    async def uninstall_linux(
        self: "BoundApp",
        *,
        wine_prefix: str = "~/.wine-photoshop",
    ) -> None:
        """Uninstall Photoshop from Linux."""
        await self.session.run_command(
            f"rm -rf {posix_path(wine_prefix)} && "
            f"rm -f ~/Desktop/photoshop.sh && "
            f"rm -f ~/Desktop/photoshop.desktop && "
            f"rm -f ~/.local/share/applications/photoshop.desktop",
            check=False,
        )

    # =========================================================================
    # Windows (native)
    # =========================================================================

    @install("windows")
    async def install_windows(
        self: "BoundApp",
        *,
        with_shortcut: bool = True,
        version: str = "cs6",
    ) -> None:
        """Install Photoshop on Windows.

        Note: This is a placeholder. In production, you would either:
        1. Use a pre-installed image with Photoshop
        2. Run the actual installer silently
        3. Use a portable version
        """
        # For WinArena-style tasks, Photoshop is typically pre-installed
        # This just verifies it exists
        result = await self.session.run_command(
            powershell(
                f'if (Test-Path "$env:ProgramFiles\\{_WINDOWS_PROGRAM}") '
                "{ 'FOUND' } else { 'NOT_FOUND' }"
            ),
            check=False,
        )

        stdout = result.get("stdout", "") if isinstance(result, dict) else str(result)
        if "NOT_FOUND" in stdout:
            # Could attempt to install via chocolatey or other means
            # For now, just note that it needs manual installation
            await self.session.run_command(
                "echo Photoshop not found. Please install manually. > "
                "%USERPROFILE%\\Desktop\\photoshop_install_note.txt",
                check=False,
            )

    @launch("windows")
    async def launch_windows(
        self: "BoundApp",
        *,
        file_path: Optional[str] = None,
    ) -> None:
        """Launch Photoshop on Windows."""
        await self.session.run_command(
            windows_start_newest(_WINDOWS_PROGRAM, file_path or None), check=False
        )
        await asyncio.sleep(5)

    @uninstall("windows")
    async def uninstall_windows(self: "BoundApp", **kwargs) -> None:
        """Uninstall Photoshop from Windows."""
        # Use Adobe's uninstaller
        await self.session.run_command(
            'if exist "%ProgramFiles%\\Common Files\\Adobe\\Installers\\*\\Setup.exe" '
            '("%ProgramFiles%\\Common Files\\Adobe\\Installers\\*\\Setup.exe" /uninstall)',
            check=False,
        )
