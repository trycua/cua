"""Async file getters - download files from VM, cloud, check existence."""

import asyncio
import os
from datetime import datetime
from pathlib import Path
from typing import Any, Dict, List, Optional, Set, Union

import pandas as pd

from ...downloads import copy_reference


async def get_cloud_file(session, config: Dict[str, Any]) -> Union[str, List[str]]:
    """Download file(s) from a URL.

    Config:
        path (str|List[str]): URL(s) to download from
        dest (str|List[str]): Destination filename(s)
        multi (bool): Whether path/dest are lists (default: False)
        gives (List[int]): Which files to return (default: [0])

    Returns:
        Path(s) to downloaded file(s)
    """
    if not config.get("multi", False):
        paths: List[str] = [config["path"]]
        dests: List[str] = [config["dest"]]
    else:
        paths = config["path"]
        dests = config["dest"]

    gives: Set[int] = set(config.get("gives", [0]))
    local_paths: List[str] = []

    for i, (url, dest) in enumerate(zip(paths, dests)):
        local_path = session.new_file(dest)
        await asyncio.to_thread(copy_reference, url, local_path)
        if i in gives:
            local_paths.append(str(local_path))

    return local_paths[0] if len(local_paths) == 1 else local_paths


async def get_vm_file(session, config: Dict[str, Any]) -> Union[Optional[str], List[Optional[str]]]:
    """Download file(s) from the VM.

    Config:
        path (str|List[str]): Path(s) on VM
        dest (str|List[str]): Local destination filename(s)
        multi (bool): Whether path/dest are lists (default: False)
        gives (List[int]): Which files to return (default: [0])
        time_suffix (bool): Append timestamp to filename (default: False)
        time_format (str): Timestamp format (default: "%Y_%m_%d")

    Returns:
        Local path(s) to downloaded file(s)
    """
    time_format = config.get("time_format", "%Y_%m_%d")

    if not config.get("multi", False):
        paths: List[str] = [config["path"]]
        dests: List[str] = [config["dest"]]

        if config.get("time_suffix", False):
            timestamp = datetime.now().strftime(time_format)
            paths = [
                (
                    p.rsplit(".", 1)[0] + timestamp + "." + p.rsplit(".", 1)[1]
                    if "." in p
                    else p + timestamp
                )
                for p in paths
            ]
            dests = [
                (
                    d.rsplit(".", 1)[0] + timestamp + "." + d.rsplit(".", 1)[1]
                    if "." in d
                    else d + timestamp
                )
                for d in dests
            ]
    else:
        paths = config["path"]
        dests = config["dest"]

    gives: Set[int] = set(config.get("gives", [0]))
    local_paths: List[Optional[str]] = []

    for i, (vm_path, dest) in enumerate(zip(paths, dests)):
        content = await session.read_bytes(vm_path)
        local_path: Optional[Path] = None
        if content is not None:
            local_path = session.new_file(dest)
            local_path.write_bytes(content)
        if i in gives:
            local_paths.append(str(local_path) if local_path else None)

    return local_paths[0] if len(local_paths) == 1 else local_paths


async def get_cache_file(session, config: Dict[str, Any]) -> str:
    """Get the path of a file this run saved earlier (the newest of that name).

    Config:
        path (str): File name

    Raises:
        RuntimeError if this run saved no such file
    """
    name = Path(config["path"]).name
    found = [path for path in session.run_dir.rglob("*") if path.name == name and path.is_file()]
    if not found:
        raise RuntimeError(f"This run saved no file named {name}")
    return str(max(found, key=lambda path: path.stat().st_mtime_ns))


async def get_content_from_vm_file(session, config: Dict[str, Any]) -> Any:
    """Get content from a VM file with specific parsing.

    Config:
        path (str): Path on VM
        file_type (str): Type of file (e.g., 'xlsx')
        file_content (str): What to extract (e.g., 'last_row')

    Returns:
        Extracted content based on file_type and file_content
    """
    path = config["path"]
    file_type = config["file_type"]
    file_content = config["file_content"]

    # Download file first
    local_path = await get_vm_file(session, {"path": path, "dest": os.path.basename(path)})

    if local_path is None:
        return None

    if file_type == "xlsx":
        if file_content == "last_row":
            df = pd.read_excel(local_path)
            last_row = df.iloc[-1]
            return last_row.astype(str).tolist()
    else:
        raise NotImplementedError(f"File type {file_type} not supported")

    return None


async def get_vm_file_exists_in_vm_folder(session, config: Dict[str, Any]) -> float:
    """Check if a file exists in a folder on the VM.

    Config:
        folder_name (str): Folder path on VM
        file_name (str): File name to check

    Returns:
        1.0 if file exists, 0.0 otherwise
    """
    folder_name = config.get("folder_name")
    file_name = config.get("file_name")

    if not folder_name or not file_name:
        return 0.0

    # Construct full path
    if "\\" in folder_name:
        file_path = f"{folder_name}\\{file_name}"
    else:
        file_path = f"{folder_name}/{file_name}"

    return 1.0 if await session.file_exists(file_path) else 0.0
