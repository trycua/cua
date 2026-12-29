"""Async File Explorer getters.

They take the parameters of the shipped tasks and answer like WAA's own
getters: some with a bool, some with the string "true" or "false". The metric
(``exact_match``) tells them apart.
"""

import asyncio
import io
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any, Dict, List, Optional

from .base import parse_bool, ps_quote, require, run_powershell

#: The home directory of the WAA user; the tasks' own paths are under it too.
HOME = "C:\\Users\\Docker"

_LIBRARY = "{http://schemas.microsoft.com/windows/2009/library}"


def _answer(value: bool) -> str:
    return "true" if value else "false"


def _decode(content: bytes) -> str:
    """Text as Notepad (UTF-8, UTF-16) or PowerShell's ``>`` (UTF-16) saves it."""
    if content.startswith((b"\xff\xfe", b"\xfe\xff")):
        return content.decode("utf-16", errors="replace")
    return content.decode("utf-8-sig", errors="replace")


async def get_vm_folder_exists_in_documents(session, config: Dict[str, Any]) -> bool:
    """Check if a folder exists in Documents.

    Config:
        folder_name (str): Name of folder to check
    """
    name = ps_quote("Documents\\" + require(config, "folder_name"))
    return parse_bool(
        await run_powershell(session, f"Test-Path -LiteralPath (Join-Path $env:USERPROFILE {name})")
    )


async def get_vm_file_exists_in_desktop(session, config: Dict[str, Any]) -> bool:
    """Check if a file exists on the Desktop.

    Config:
        file_name (str): Name of file to check
    """
    name = ps_quote("Desktop\\" + require(config, "file_name"))
    return parse_bool(
        await run_powershell(session, f"Test-Path -LiteralPath (Join-Path $env:USERPROFILE {name})")
    )


async def get_vm_active_window_title(session, config: Dict[str, Any]) -> Optional[str]:
    """Get the title of the currently active window."""
    raise NotImplementedError("vm_active_window_title is not available through the session")


async def get_is_file_hidden(session, config: Dict[str, Any]) -> str:
    """Check if a file is hidden ("false" if there is no such file).

    Config:
        file_path (str): Path to the file
    """
    path = ps_quote(require(config, "file_path"))
    result = await run_powershell(
        session,
        f"$file = Get-Item -LiteralPath {path} -Force -ErrorAction SilentlyContinue\n"
        "[bool]($file.Attributes -band [System.IO.FileAttributes]::Hidden)",
    )
    return _answer(parse_bool(result))


async def get_are_files_sorted_by_modified_time(session, config: Dict[str, Any]) -> bool:
    """Check if a File Explorer window shows the directory sorted by date modified.

    Config:
        directory (str): Directory path
    """
    directory = ps_quote(require(config, "directory"))
    # The order is a property of the window (IShellFolderViewDual3.SortColumns,
    # such as "prop:-System.DateModified;"), not of the directory on disk.
    result = await run_powershell(
        session,
        f"""$sorted = $false
foreach ($window in (New-Object -ComObject Shell.Application).Windows()) {{
    $view = $window.Document
    if ($view.Folder.Self.Path -eq {directory}) {{
        $sorted = $sorted -or ($view.SortColumns -match '^prop:[+-]?System\\.DateModified;')
    }}
}}
$sorted""",
    )
    return parse_bool(result)


async def get_is_details_view(session, config: Dict[str, Any]) -> bool:
    """Check if File Explorer is in details view."""
    raise NotImplementedError("is_details_view needs UI automation")


async def get_all_png_file_names(session, config: Dict[str, Any]) -> str:
    """Check if a text file lists exactly the PNG files of a folder, one per line.

    Config:
        folder_path (str): The folder
        file_path (str): The text file the agent wrote
    """
    content = await session.read_bytes(require(config, "file_path"))
    names = await session.list_dir(require(config, "folder_path"))
    if content is None or names is None:
        return "false"
    listed = set(_decode(content).splitlines())
    return _answer(listed == {name for name in names if name.lower().endswith(".png")})


def _is_locked_projects_archive(content: bytes, password: str) -> bool:
    import py7zr

    wanted = "OldProjects/example.txt"

    def opens(password: Optional[str]) -> bool:
        with tempfile.TemporaryDirectory(prefix="cua-bench-7z-") as folder:
            try:
                with py7zr.SevenZipFile(io.BytesIO(content), "r", password=password) as archive:
                    archive.extract(path=folder, targets=[wanted])
            except Exception:  # noqa: BLE001 - not a 7z archive, or not this password
                return False
            return (Path(folder) / wanted).is_file()

    # needs_password() is no help: it is true for every archive opened with one.
    return opens(password) and not opens(None)


async def get_zipped_folder_in_desktop(session, config: Dict[str, Any]) -> str:
    """Check for a password-protected 7z archive of the OldProjects folder.

    Config:
        filename (str): Path of the archive on the VM
        password (str): The password that has to open it
    """
    password = require(config, "password")
    content = await session.read_bytes(require(config, "filename"))
    if content is None:
        return "false"
    return _answer(await asyncio.to_thread(_is_locked_projects_archive, content, password))


async def get_is_all_docx_in_archive(session, config: Dict[str, Any]) -> str:
    """Check if the .docx files of a folder were moved to its Archive subfolder.

    Config:
        folder_path (str): The folder
    """
    folder = require(config, "folder_path").rstrip("\\/")

    async def files(path: str) -> List[str]:
        names = await session.list_dir(path) or []
        return [
            name
            for name in names
            if name.lower().endswith(".docx")
            or not await session.directory_exists(f"{path}\\{name}")
        ]

    archived = await files(f"{folder}\\Archive")
    if not archived or not all(name.lower().endswith(".docx") for name in archived):
        return "false"
    return _answer(not any(name.lower().endswith(".docx") for name in await files(folder)))


async def get_is_directory_read_only_for_user(session, config: Dict[str, Any]) -> bool:
    """Check if the directory's permissions let a user read it but not write to it.

    Config:
        directory (str): Directory path
        user (str): Username
    """
    directory = ps_quote(require(config, "directory"))
    user = ps_quote(require(config, "user"))
    # Compare the bits: names such as "Modify" and "FullControl" include writing.
    result = await run_powershell(
        session,
        f"""$read = [int][System.Security.AccessControl.FileSystemRights]'ReadData'
$write = [int][System.Security.AccessControl.FileSystemRights]'WriteData, AppendData, WriteAttributes, WriteExtendedAttributes'
$allowed = 0
$denied = 0
foreach ($rule in (Get-Acl -LiteralPath {directory}).Access) {{
    if ($rule.IdentityReference.Value.Split('\\')[-1] -ne {user}) {{ continue }}
    if ($rule.AccessControlType -eq 'Allow') {{ $allowed = $allowed -bor [int]$rule.FileSystemRights }}
    else {{ $denied = $denied -bor [int]$rule.FileSystemRights }}
}}
$rights = $allowed -band (-bnot $denied)
(($rights -band $read) -ne 0) -and (($rights -band $write) -eq 0)""",
    )
    return parse_bool(result)


async def get_are_all_images_tagged(session, config: Dict[str, Any]) -> bool:
    """Check if all images in directory have tags."""
    raise NotImplementedError("are_all_images_tagged")


async def get_is_file_desktop(session, config: Dict[str, Any]) -> str:
    """Check if a file is on the desktop.

    Config:
        filename (str): Name of file; ``file_name``, as in the other getters, works too
    """
    config = {**config, "file_name": config.get("filename") or config.get("file_name")}
    return _answer(await get_vm_file_exists_in_desktop(session, config))


async def get_vm_library_folders(session, config: Dict[str, Any]) -> Optional[List[str]]:
    """Get the folders of a Windows library, sorted; None if there is no such library.

    Config:
        library_name (str): Library name
    """
    name = require(config, "library_name")
    content = await session.read_bytes(
        f"{HOME}\\AppData\\Roaming\\Microsoft\\Windows\\Libraries\\{name}.library-ms"
    )
    if content is None:
        return None
    urls = ET.fromstring(content).iterfind(
        f"{_LIBRARY}searchConnectorDescriptionList/{_LIBRARY}searchConnectorDescription/"
        f"{_LIBRARY}simpleLocation/{_LIBRARY}url"
    )
    return sorted(url.text or "" for url in urls)


async def get_is_files_moved_downloads(session, config: Dict[str, Any]) -> str:
    """Check if a file of a Downloads subfolder was moved to OldDownloads with its folder.

    Config:
        folder_name (str): The subfolder
        file_name (str): The file in it
    """
    path = f"{require(config, 'folder_name')}\\{require(config, 'file_name')}"
    return _answer(
        await session.file_exists(f"{HOME}\\OldDownloads\\{path}")
        and not await session.file_exists(f"{HOME}\\Downloads\\{path}")
    )


async def get_is_file_saved_desktop(session, config: Dict[str, Any]) -> str:
    """Check if a text file on the desktop contains a text.

    Config:
        filename (str): Name of file
        textcontent (str): Text it has to contain
    """
    text = require(config, "textcontent")
    content = await session.read_bytes(f"{HOME}\\Desktop\\{require(config, 'filename')}")
    return _answer(content is not None and text in _decode(content))
