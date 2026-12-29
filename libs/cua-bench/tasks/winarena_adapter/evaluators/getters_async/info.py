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


async def get_vm_wallpaper(session, config: Dict[str, Any]) -> Optional[str]:
    """Save the current wallpaper image locally.

    Config:
        dest (str): Local file name

    Returns:
        Path of the local copy, or None if there is no wallpaper image
    """
    result = await run_powershell(
        session, "(Get-ItemProperty 'HKCU:\\Control Panel\\Desktop' -Name Wallpaper).Wallpaper"
    )
    if result["exit_code"] != 0:
        raise RuntimeError(f"cannot read the wallpaper setting: {result['stderr']}")

    wallpaper_path = result["stdout"].strip()
    content = await session.read_bytes(wallpaper_path) if wallpaper_path else None
    if content is None:
        return None
    local_path = session.new_file(require(config, "dest"))
    local_path.write_bytes(content)
    return str(local_path)


async def get_list_directory(session, config: Dict[str, Any]) -> Optional[List[str]]:
    """List contents of a directory.

    Config:
        path (str): Directory path

    Returns:
        List of filenames, or None
    """
    return await session.list_dir(require(config, "path"))
