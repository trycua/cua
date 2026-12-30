"""Shared Windows unattended install helpers.

Used by both the QEMU builder and Hyper-V runtime to create Windows images
from scratch via Autounattend.xml + CUA server setup script.
"""

from __future__ import annotations

import logging
import os
import shutil
import urllib.request
from pathlib import Path
from typing import Optional
from xml.sax.saxutils import escape

from cua_sandbox._atomic import atomic_file, sha256_file
from cua_sandbox._download import STALL_TIMEOUT, save_response
from cua_sandbox._paths import cua_home

logger = logging.getLogger(__name__)


# ── Download helpers ────────────────────────────────────────────────────────

#: Path on Microsoft's download server and SHA-256 of each evaluation ISO
#: (English, x64). The Evaluation Center links move to new builds, so the build
#: is named here; update both parts together.
WINDOWS_ISOS = {
    "11": (
        "dbazure/888969d5-f34g-4e03-ac9d-1f9786c66749/26200.6584.250915-1905.25h2_ge_release_svc_refresh_CLIENTENTERPRISEEVAL_OEMRET_x64FRE_en-us.iso",
        "a61adeab895ef5a4db436e0a7011c92a2ff17bb0357f58b13bbc4062e535e7b9",
    ),
    "10": (
        "dbazure/988969d5-f34g-4e03-ac9d-1f9786c66750/19045.2006.220908-0225.22h2_release_svc_refresh_CLIENTENTERPRISEEVAL_OEMRET_x64FRE_en-us.iso",
        "ef7312733a9f5d7d51cfa04ac497671995674ca5e1058d5164d6028f0938d668",
    ),
    "server-2025": (
        "dbazure/998969d5-f34g-4e03-ac9d-1f9786c66749/26100.32230.260111-0550.lt_release_svc_refresh_SERVER_EVAL_x64FRE_en-us.iso",
        "7b052573ba7894c9924e3e87ba732ccd354d18cb75a883efa9b900ea125bfd51",
    ),
    "server-2022": (
        "sg/download/888969d5-f34g-4e03-ac9d-1f9786c66749/SERVER_EVAL_x64FRE_en-us.iso",
        "3e4fa6d8507b554856fc9ca6079cc402df11a8b79344871669f0251535255325",
    ),
    "server-2019": (
        "dbazure/988969d5-f34g-4e03-ac9d-1f9786c66749/17763.3650.221105-1748.rs5_release_svc_refresh_SERVER_EVAL_x64FRE_en-us.iso",
        "6dae072e7f78f4ccab74a45341de0d6e2d45c39be25f1f5920a2ab4f51d7bcbb",
    ),
}


def _retrieve(url: str, path: str) -> None:
    """Download ``url`` to ``path``; a stalled or shortened download raises."""
    with urllib.request.urlopen(url, timeout=STALL_TIMEOUT) as response:
        save_response(response, Path(path))


def download_file(url: str, dest: Path, description: str = "", *, sha256: str) -> Path:
    """Download a file, skipping if ``dest`` already has the content ``sha256``.

    ``dest`` only appears, or is replaced, once the download is complete and
    matches ``sha256``.
    """
    if dest.exists():
        if not dest.is_file():
            raise RuntimeError(f"Expected a file at {dest}")
        if (got := sha256_file(dest)) == sha256:
            logger.info(f"Already downloaded: {dest}")
            return dest
        logger.warning(
            f"Cached {description or dest.name} at {dest} does not match sha256 "
            f"(expected {sha256}, got {got}); re-downloading"
        )
    logger.info(f"Downloading {description or url} → {dest}")
    with atomic_file(dest) as partial:
        _retrieve(url, str(partial))
        if (got := sha256_file(partial)) != sha256:
            raise RuntimeError(
                f"{description or url} does not match the pinned release "
                f"(expected {sha256}, got {got})"
            )
    logger.info(f"Downloaded {dest.stat().st_size / 1024 / 1024:.0f} MB")
    return dest


def _iso_version(version: str) -> str:
    """The ``WINDOWS_ISOS`` name of ``version``: "2022" is "server-2022"."""
    return f"server-{version}" if version in ("2019", "2022", "2025") else version


def download_windows_iso(
    version: str = "11",
    dest: Optional[Path] = None,
    iso_path: Optional[str] = None,
) -> Path:
    """Get a Windows ISO. If iso_path is given, use it directly; otherwise
    download the pinned one of ``WINDOWS_ISOS``."""
    if iso_path:
        p = Path(iso_path)
        if not p.exists():
            raise FileNotFoundError(f"Windows ISO not found: {iso_path}")
        return p

    version = _iso_version(version)
    if version not in WINDOWS_ISOS:
        raise ValueError(
            f"Cannot auto-download Windows {version}. "
            f"Supported: {', '.join(WINDOWS_ISOS)}. "
            f"Or provide --iso-path to use your own ISO."
        )
    path, sha256 = WINDOWS_ISOS[version]
    dest_dir = dest or cua_home() / "cua-sandbox" / "iso"

    return download_file(
        f"https://software-static.download.prss.microsoft.com/{path}",
        dest_dir / f"windows-{version}.iso",
        f"Windows {version} evaluation ISO (5 to 8 GB)",
        sha256=sha256,
    )


# ── Autounattend.xml generation ─────────────────────────────────────────────


def generate_autounattend_xml(
    product_key: Optional[str] = None,
    *,
    include_virtio_drivers: bool = True,
    version: str = "11",
    username: Optional[str] = None,
) -> str:
    """Generate a Windows Autounattend.xml for unattended installation.

    The local administrator account is ``username``, else the CUA_WINDOWS_USER environment variable, else "User"
    (Windows Agent Arena tasks assume the user Docker, so a benchmark image sets CUA_WINDOWS_USER=Docker).

    Args:
        product_key: Windows product key. If None, uses generic key for edition.
        include_virtio_drivers: Include VirtIO driver paths in WinPE pass.
            Set False for Hyper-V (has enlightened drivers built-in).
        version: Windows version - "11", "10", "server-2022", "server-2025", etc.
    """
    version = _iso_version(version)
    is_server = version.startswith("server-")

    # KMS Generic Volume License Keys (GVLKs) for Server editions
    # https://learn.microsoft.com/en-us/windows-server/get-started/kms-client-activation-keys
    _server_gvlks = {
        "server-2025": "TVRH6-WHNXV-R9WG3-9XRFY-MY832",  # Standard
        "server-2022": "VDYBN-27WPP-V4HQT-9VMD4-VMK7H",  # Standard
        "server-2019": "N69G4-B89J2-4G8F4-WWYCC-J464C",  # Standard
    }

    key_section = ""
    if product_key:
        key_section = f"""<ProductKey>
          <Key>{escape(product_key)}</Key>
        </ProductKey>"""
    elif is_server:
        # Server eval ISOs: omit product key entirely. The eval ISO has its own
        # built-in eval key. GVLKs are for volume license media only.
        # Users with SPLA can inject their GVLK via the product_key parameter.
        pass
    else:
        key_section = """<ProductKey>
          <Key>VK7JG-NPHTM-C97JM-9MPGT-3V66T</Key>
        </ProductKey>"""

    # Image selection: use /IMAGE/NAME for reliability (index varies by ISO).
    # For server eval ISOs, standard pattern is:
    #   "Windows Server 2022 Standard Evaluation (Desktop Experience)"
    # For desktop: /IMAGE/INDEX = 1 (single-edition ISOs)
    _server_image_names = {
        "server-2022": "Windows Server 2022 Standard Evaluation (Desktop Experience)",
        "server-2025": "Windows Server 2025 Standard Evaluation (Desktop Experience)",
        "server-2019": "Windows Server 2019 SERVERDATACENTEREVAL",
    }
    if is_server:
        image_name = _server_image_names.get(version)
        # Use /IMAGE/NAME for server (more reliable than index)
        image_select_key = "/IMAGE/NAME"
        image_select_value = (
            image_name
            or f"Windows Server {version.split('-')[1]} Standard Evaluation (Desktop Experience)"
        )
    else:
        image_select_key = "/IMAGE/INDEX"
        image_select_value = "1"

    virtio_section = ""
    if include_virtio_drivers:
        virtio_section = """
    <component name="Microsoft-Windows-PnpCustomizationsWinPE" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <DriverPaths>
        <PathAndCredentials wcm:action="add" wcm:keyValue="1">
          <Path>D:\\viostor\\w11\\amd64</Path>
        </PathAndCredentials>
        <PathAndCredentials wcm:action="add" wcm:keyValue="2">
          <Path>E:\\viostor\\w11\\amd64</Path>
        </PathAndCredentials>
        <PathAndCredentials wcm:action="add" wcm:keyValue="3">
          <Path>F:\\viostor\\w11\\amd64</Path>
        </PathAndCredentials>
        <PathAndCredentials wcm:action="add" wcm:keyValue="4">
          <Path>D:\\NetKVM\\w11\\amd64</Path>
        </PathAndCredentials>
        <PathAndCredentials wcm:action="add" wcm:keyValue="5">
          <Path>E:\\NetKVM\\w11\\amd64</Path>
        </PathAndCredentials>
        <PathAndCredentials wcm:action="add" wcm:keyValue="6">
          <Path>F:\\NetKVM\\w11\\amd64</Path>
        </PathAndCredentials>
      </DriverPaths>
    </component>"""

    account = escape(username or os.environ.get("CUA_WINDOWS_USER") or "User")
    return f"""<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
  <settings pass="windowsPE">
    <component name="Microsoft-Windows-International-Core-WinPE" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <SetupUILanguage>
        <UILanguage>en-US</UILanguage>
      </SetupUILanguage>
      <InputLocale>0409:00000409</InputLocale>
      <SystemLocale>en-US</SystemLocale>
      <UILanguage>en-US</UILanguage>
      <UserLocale>en-US</UserLocale>
    </component>{virtio_section}
    <component name="Microsoft-Windows-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <DiskConfiguration>
        <Disk wcm:action="add">
          <DiskID>0</DiskID>
          <WillWipeDisk>true</WillWipeDisk>
          <CreatePartitions>
            <CreatePartition wcm:action="add">
              <Order>1</Order>
              <Type>EFI</Type>
              <Size>128</Size>
            </CreatePartition>
            <CreatePartition wcm:action="add">
              <Order>2</Order>
              <Type>MSR</Type>
              <Size>128</Size>
            </CreatePartition>
            <CreatePartition wcm:action="add">
              <Order>3</Order>
              <Type>Primary</Type>
              <Extend>true</Extend>
            </CreatePartition>
          </CreatePartitions>
          <ModifyPartitions>
            <ModifyPartition wcm:action="add">
              <Order>1</Order>
              <PartitionID>1</PartitionID>
              <Label>System</Label>
              <Format>FAT32</Format>
            </ModifyPartition>
            <ModifyPartition wcm:action="add">
              <Order>2</Order>
              <PartitionID>2</PartitionID>
            </ModifyPartition>
            <ModifyPartition wcm:action="add">
              <Order>3</Order>
              <PartitionID>3</PartitionID>
              <Label>Windows</Label>
              <Letter>C</Letter>
              <Format>NTFS</Format>
            </ModifyPartition>
          </ModifyPartitions>
        </Disk>
      </DiskConfiguration>
      <ImageInstall>
        <OSImage>
          <InstallTo>
            <DiskID>0</DiskID>
            <PartitionID>3</PartitionID>
          </InstallTo>
          <InstallFrom>
            <MetaData wcm:action="add">
              <Key>{image_select_key}</Key>
              <Value>{image_select_value}</Value>
            </MetaData>
          </InstallFrom>
          <InstallToAvailablePartition>false</InstallToAvailablePartition>
        </OSImage>
      </ImageInstall>
      <UserData>
        <AcceptEula>true</AcceptEula>
        <FullName>User</FullName>
        <Organization>CUA</Organization>
        {key_section}
      </UserData>
      <EnableFirewall>false</EnableFirewall>
      <RunSynchronous>
        <RunSynchronousCommand wcm:action="add">
          <Order>1</Order>
          <Path>reg.exe add "HKLM\\SYSTEM\\Setup\\LabConfig" /v BypassTPMCheck /t REG_DWORD /d 1 /f</Path>
        </RunSynchronousCommand>
        <RunSynchronousCommand wcm:action="add">
          <Order>2</Order>
          <Path>reg.exe add "HKLM\\SYSTEM\\Setup\\LabConfig" /v BypassSecureBootCheck /t REG_DWORD /d 1 /f</Path>
        </RunSynchronousCommand>
        <RunSynchronousCommand wcm:action="add">
          <Order>3</Order>
          <Path>reg.exe add "HKLM\\SYSTEM\\Setup\\LabConfig" /v BypassRAMCheck /t REG_DWORD /d 1 /f</Path>
        </RunSynchronousCommand>
        <RunSynchronousCommand wcm:action="add">
          <Order>4</Order>
          <Path>reg.exe add "HKLM\\SYSTEM\\Setup\\MoSetup" /v AllowUpgradesWithUnsupportedTPMOrCPU /t REG_DWORD /d 1 /f</Path>
        </RunSynchronousCommand>
      </RunSynchronous>
    </component>
  </settings>
  <settings pass="offlineServicing">
    <component name="Microsoft-Windows-LUA-Settings" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <EnableLUA>false</EnableLUA>
    </component>
  </settings>
  <settings pass="specialize">
    <component name="Microsoft-Windows-Deployment" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <RunSynchronous>
        <RunSynchronousCommand wcm:action="add">
          <Order>1</Order>
          <Path>reg.exe add "HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\OOBE" /v BypassNRO /t REG_DWORD /d 1 /f</Path>
        </RunSynchronousCommand>
      </RunSynchronous>
    </component>
    <component name="Microsoft-Windows-TerminalServices-LocalSessionManager" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <fDenyTSConnections>false</fDenyTSConnections>
    </component>
    <component name="Microsoft-Windows-TerminalServices-RDP-WinStationExtensions" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <UserAuthentication>0</UserAuthentication>
    </component>
    <component name="Networking-MPSSVC-Svc" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <FirewallGroups>
        <FirewallGroup wcm:action="add" wcm:keyValue="RemoteDesktop">
          <Active>true</Active>
          <Profile>all</Profile>
          <Group>@FirewallAPI.dll,-28752</Group>
        </FirewallGroup>
      </FirewallGroups>
    </component>
  </settings>
  <settings pass="oobeSystem">
    <component name="Microsoft-Windows-Shell-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <UserAccounts>
        <LocalAccounts>
          <LocalAccount wcm:action="add">
            <Name>{account}</Name>
            <Group>Administrators</Group>
            <Password>
              <Value />
              <PlainText>true</PlainText>
            </Password>
          </LocalAccount>
        </LocalAccounts>
      </UserAccounts>
      <AutoLogon>
        <Username>{account}</Username>
        <Enabled>true</Enabled>
        <LogonCount>65432</LogonCount>
        <Password>
          <Value />
          <PlainText>true</PlainText>
        </Password>
      </AutoLogon>
      <Display>
        <ColorDepth>32</ColorDepth>
        <HorizontalResolution>1280</HorizontalResolution>
        <VerticalResolution>720</VerticalResolution>
      </Display>
      <OOBE>
        <HideEULAPage>true</HideEULAPage>
        <HideLocalAccountScreen>true</HideLocalAccountScreen>
        <HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>
        <HideOnlineAccountScreens>true</HideOnlineAccountScreens>
        <HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>
        <NetworkLocation>Home</NetworkLocation>
        <ProtectYourPC>3</ProtectYourPC>
        <SkipUserOOBE>true</SkipUserOOBE>
        <SkipMachineOOBE>true</SkipMachineOOBE>
      </OOBE>
      <FirstLogonCommands>
        <SynchronousCommand wcm:action="add">
          <Order>1</Order>
          <CommandLine>cmd /C POWERCFG -H OFF</CommandLine>
          <Description>Disable Hibernation</Description>
        </SynchronousCommand>
        <SynchronousCommand wcm:action="add">
          <Order>2</Order>
          <CommandLine>cmd /C POWERCFG -X -monitor-timeout-ac 0</CommandLine>
          <Description>Disable monitor blanking</Description>
        </SynchronousCommand>
        <SynchronousCommand wcm:action="add">
          <Order>3</Order>
          <CommandLine>cmd /C POWERCFG -X -standby-timeout-ac 0</CommandLine>
          <Description>Disable Sleep</Description>
        </SynchronousCommand>
        <SynchronousCommand wcm:action="add">
          <Order>4</Order>
          <CommandLine>reg.exe add "HKLM\\SOFTWARE\\Policies\\Microsoft\\Windows\\WindowsUpdate\\AU" /v "NoAutoUpdate" /t REG_DWORD /d 1 /f</CommandLine>
          <Description>Disable Windows Update</Description>
        </SynchronousCommand>
        <SynchronousCommand wcm:action="add">
          <Order>5</Order>
          <CommandLine>powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "foreach ($d in [System.IO.DriveInfo]::GetDrives()) {{ $f = Join-Path $d.Name 'setup-spacesd.ps1'; if (Test-Path $f) {{ &amp; $f; break }} }}"</CommandLine>
          <Description>Install cua-spacesd</Description>
        </SynchronousCommand>
      </FirstLogonCommands>
    </component>
  </settings>
</unattend>"""


def create_unattend_iso(
    work_dir: Path,
    product_key: Optional[str] = None,
    *,
    include_virtio_drivers: bool = True,
    include_startup_nsh: bool = True,
    version: str = "11",
) -> Path:
    """Create a small data-only ISO containing Autounattend.xml + setup script.

    Args:
        include_virtio_drivers: Include VirtIO driver paths (QEMU needs them, Hyper-V doesn't).
        include_startup_nsh: Include UEFI shell startup.nsh (QEMU/OVMF needs it, Hyper-V doesn't).
        version: Windows version for autounattend generation.
    """
    unattend_iso = work_dir / "unattend.iso"
    if unattend_iso.exists():
        logger.info(f"Using cached unattend ISO: {unattend_iso}")
        return unattend_iso

    xml = generate_autounattend_xml(
        product_key, include_virtio_drivers=include_virtio_drivers, version=version
    )
    xml_path = work_dir / "Autounattend.xml"
    xml_path.write_text(xml, encoding="utf-8")

    from cua_sandbox.builder.build import SETUP_SPACESD_PS1

    setup_path = work_dir / "setup-spacesd.ps1"
    setup_path.write_text(SETUP_SPACESD_PS1, encoding="utf-8")

    iso_src = work_dir / "unattend-iso"
    iso_src.mkdir(parents=True, exist_ok=True)
    shutil.copy2(xml_path, iso_src / "Autounattend.xml")
    shutil.copy2(setup_path, iso_src / "setup-spacesd.ps1")

    if include_startup_nsh:
        startup_nsh = work_dir / "startup.nsh"
        startup_nsh.write_text("FS0:\\EFI\\BOOT\\BOOTX64.EFI\n", encoding="utf-8")
        shutil.copy2(startup_nsh, iso_src / "startup.nsh")

    _create_data_iso(iso_src, unattend_iso, "OEMDRV")
    logger.info(f"Created unattend ISO: {unattend_iso}")
    return unattend_iso


def _create_data_iso(src_dir: Path, dest_iso: Path, label: str = "OEMDRV") -> None:
    """Create a data-only ISO using pycdlib (pure Python, cross-platform)."""
    import pycdlib

    iso = pycdlib.PyCdlib()
    iso.new(joliet=3, vol_ident=label)

    for f in src_dir.iterdir():
        if not f.is_file():
            continue
        iso_name = f.name.upper().replace("-", "_")
        if "." in iso_name:
            base, ext = iso_name.rsplit(".", 1)
            iso9660_name = f"/{base[:8]}.{ext[:3]};1"
        else:
            iso9660_name = f"/{iso_name[:8]}.;1"
        iso.add_file(
            str(f),
            iso_path=iso9660_name,
            joliet_path=f"/{f.name}",
        )

    with atomic_file(dest_iso) as partial:
        iso.write(str(partial))
        iso.close()
