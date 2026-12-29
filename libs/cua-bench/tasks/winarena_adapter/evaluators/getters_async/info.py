"""Async info getters - screen size, window info, wallpaper."""

from typing import Any, Dict, List, Optional

from .base import require, run_powershell


async def get_vm_screen_size(session, config: Dict[str, Any]) -> Optional[Dict[str, int]]:
    """Get the VM screen size.

    Returns:
        Dict with 'width' and 'height', or None
    """
    return await session.get_screen_size()


async def get_vm_window_size(session, config: Dict[str, Any]) -> Optional[Dict[str, int]]:
    """Get the size of a window.

    Config:
        app_class_name (str): Application class name or window ID

    Returns:
        Dict with 'width' and 'height', or None
    """
    raise NotImplementedError("vm_window_size is not available through the session")


async def get_vm_wallpaper(session, config: Dict[str, Any]) -> Optional[bytes]:
    """Get the current wallpaper image.

    Returns:
        Wallpaper image as bytes, or None
    """
    result = await run_powershell(
        session, "(Get-ItemProperty 'HKCU:\\Control Panel\\Desktop' -Name Wallpaper).Wallpaper"
    )

    if result["exit_code"] == 0 and result["stdout"]:
        wallpaper_path = result["stdout"].strip()
        if wallpaper_path:
            return await session.read_bytes(wallpaper_path)

    return None


async def get_list_directory(session, config: Dict[str, Any]) -> Optional[List[str]]:
    """List contents of a directory.

    Config:
        path (str): Directory path

    Returns:
        List of filenames, or None
    """
    return await session.list_dir(require(config, "path"))
