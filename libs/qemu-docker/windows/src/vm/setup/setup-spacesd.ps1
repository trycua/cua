# Setup cua-spacesd on Windows 11
# Installs the in-sandbox daemon and a scheduled task that serves gRPC +
# gRPC-Web on 0.0.0.0:3211 in the logged-on user's interactive session.
#
# Release artifact:
#   https://github.com/trycua/cua/releases/download/cua-spacesd-v<VERSION>/cua-spacesd-x86_64-pc-windows-msvc.zip
# It must match a SHA-256 that does not come from the release: the one of
# $DefaultVersion is below, another CUA_SPACESD_VERSION needs CUA_SPACESD_SHA256.
#
# Token: CUA_ENV_TOKEN, else C:\ProgramData\cua\env-token (copied from
# C:\OEM\env-token when provided, otherwise generated). The token reaches the
# driver through the environment, never the command line.

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Continue'

$scriptFolder = "C:\OEM"
Import-Module (Join-Path $scriptFolder -ChildPath "setup-utils.psm1")

$LogDir = "C:\Windows\Temp"
if (!(Test-Path $LogDir)) { New-Item -ItemType Directory -Force -Path $LogDir | Out-Null }
$RunId = (Get-Date -Format 'yyyyMMdd_HHmmss') + "_" + $PID
$script:LogFile = Join-Path $LogDir ("setup_spacesd_" + $RunId + ".log")

$DefaultVersion = '0.1.0'
$DefaultSha256 = 'fe2d1df18d5b5e9d7fdeedb7dbce5968c37214e1f4a90c8e42c13c254d8122b7'
$Version = if ($env:CUA_SPACESD_VERSION) { $env:CUA_SPACESD_VERSION } elseif ($env:CUA_GUESTD_VERSION) { $env:CUA_GUESTD_VERSION } else { $DefaultVersion }
$Port = if ($env:CUA_ENV_PORT) { $env:CUA_ENV_PORT } else { '3211' }
$InstallDir = 'C:\Program Files\cua-spacesd'
$DataDir = 'C:\ProgramData\cua'
$TokenFile = Join-Path $DataDir 'env-token'
$Username = 'Docker'  # Default user for Dockur Windows
$Url = "https://github.com/trycua/cua/releases/download/cua-spacesd-v$Version/cua-spacesd-x86_64-pc-windows-msvc.zip"

$PinnedSha256 = $env:CUA_SPACESD_SHA256
if (-not $PinnedSha256) {
  if ($Version -ne $DefaultVersion) { throw "cua-spacesd $Version needs CUA_SPACESD_SHA256" }
  $PinnedSha256 = $DefaultSha256
}

Write-Log -LogFile $script:LogFile -Message "=== Installing cua-spacesd $Version ==="

New-Item -ItemType Directory -Force -Path $InstallDir, $DataDir | Out-Null
$zip = Join-Path $env:TEMP 'cua-spacesd.zip'
$installed = $false
for ($i = 1; $i -le 5; $i++) {
  try {
    # The published <asset>.sha256 must match before anything is unpacked.
    Invoke-WebRequest -Uri "$Url.sha256" -OutFile "$zip.sha256" -UseBasicParsing -TimeoutSec 60 -ErrorAction Stop
    $sha256 = ((Get-Content -Raw -LiteralPath "$zip.sha256" -ErrorAction Stop).Trim() -split '\s+')[0]
    if ($sha256 -ne $PinnedSha256) { throw "$Url is published with SHA-256 $sha256, not $PinnedSha256" }
    if (-not (Invoke-DownloadFileFromAvailableMirrors -mirrorUrls $Url -sha256 $sha256 -outfile $zip)) {
      throw "no verified copy of $Url"
    }
    Expand-Archive -Path $zip -DestinationPath $InstallDir -Force -ErrorAction Stop
    $installed = $true
    break
  } catch {
    Write-Log -LogFile $script:LogFile -Message "Download attempt $i failed: $($_.Exception.Message)"
    Start-Sleep -Seconds ($i * 5)
  }
}
if (-not $installed) { throw "Failed to download $Url" }
$Exe = Join-Path $InstallDir 'cua-spacesd.exe'
Write-Log -LogFile $script:LogFile -Message "cua-spacesd installed at $Exe"

# Persistent token
$oemToken = Join-Path $scriptFolder 'env-token'
$token = ''
foreach ($source in $oemToken, $TokenFile) {
  if (-not $token -and (Test-Path $source)) { $token = "$(Get-Content -Raw $source)".Trim() }
}
if (-not $token) {
  $bytes = New-Object byte[] 32
  [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
  $token = ($bytes | ForEach-Object { $_.ToString('x2') }) -join ''
}
# Whoever has the token controls this desktop, and every local user can read new
# files in ProgramData. So the file is closed to them before the token goes in:
# SYSTEM and Administrators own it, the user the daemon runs as may read it.
Remove-Item $TokenFile -Force -ErrorAction SilentlyContinue
New-Item -ItemType File -Path $TokenFile -Force -ErrorAction Stop | Out-Null
icacls $TokenFile /inheritance:r /grant:r '*S-1-5-18:F' '*S-1-5-32-544:F' "${Username}:R" | Out-Null
if ($LASTEXITCODE -ne 0) { throw "Could not restrict access to $TokenFile" }
Set-Content -Path $TokenFile -Value $token -NoNewline -Encoding ASCII -ErrorAction Stop
# The copy next to the setup scripts is still open to every local user.
if (Test-Path $oemToken) { Remove-Item $oemToken -Force -ErrorAction Stop }
Write-Log -LogFile $script:LogFile -Message "Token stored at $TokenFile"

try {
  netsh advfirewall firewall add rule name="cua-spacesd $Port" dir=in action=allow protocol=TCP localport=$Port | Out-Null
} catch {
  Write-Log -LogFile $script:LogFile -Message "Firewall rule warning: $($_.Exception.Message)"
}

$StartScript = Join-Path $InstallDir 'start-spacesd.ps1'
$StartScriptContent = @"
param()
`$token = `$env:CUA_ENV_TOKEN
if (-not `$token) { `$token = (Get-Content -Raw '$TokenFile').Trim() }
if (-not `$token) { throw 'no cua-spacesd token' }
`$env:CUA_ENV_TOKEN = `$token
while (`$true) {
    & '$Exe' --listen '0.0.0.0:$Port'
    Start-Sleep -Seconds 5
}
"@
Set-Content -Path $StartScript -Value $StartScriptContent -Encoding UTF8

$VbsWrapper = Join-Path $InstallDir 'start-spacesd-hidden.vbs'
# Waits for the daemon loop, so the task counts as running. The task is started
# both at logon and by on-logon.ps1, and a second start must not add a second loop.
$VbsContent = @"
Set objShell = CreateObject("WScript.Shell")
objShell.Run "powershell.exe -NoProfile -ExecutionPolicy Bypass -File ""$StartScript""", 0, True
"@
Set-Content -Path $VbsWrapper -Value $VbsContent -Encoding ASCII

try {
  $TaskName = 'Cua-Spacesd'
  $existingTask = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
  if ($existingTask) { Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false }

  $Action = New-ScheduledTaskAction -Execute 'wscript.exe' -Argument "`"$VbsWrapper`""
  $UserId = "$env:COMPUTERNAME\$Username"
  $Trigger = New-ScheduledTaskTrigger -AtLogOn -User $UserId
  # Interactive session is required for screen capture and input
  $Principal = New-ScheduledTaskPrincipal -UserId $UserId -LogonType Interactive -RunLevel Highest
  $Settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -StartWhenAvailable `
    -RestartCount 999 `
    -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew `
    -Hidden
  Register-ScheduledTask -TaskName $TaskName -Action $Action -Trigger $Trigger `
    -Principal $Principal -Settings $Settings -Force | Out-Null
  Write-Log -LogFile $script:LogFile -Message "Scheduled task '$TaskName' registered"
} catch {
  Write-Log -LogFile $script:LogFile -Message "Scheduled task setup error: $($_.Exception.Message)"
  throw
}

Write-Log -LogFile $script:LogFile -Message "=== cua-spacesd setup completed ==="
exit 0
