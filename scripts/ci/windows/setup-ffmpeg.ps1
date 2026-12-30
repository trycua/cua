# Ensure FFmpeg is available for Windows E2E trajectory recording.
#
# FFmpeg already on PATH is used as is. Otherwise this installs exactly one
# release, checked against the digest below before anything is unpacked. To
# move the pin, change both values together:
#   gh api repos/GyanD/codexffmpeg/releases/tags/<version> --jq '.assets[] | .name + " " + .digest'
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$ffmpegVersion = "9.1"
$expectedSha256 = "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd"

# The gyan.dev builds, from the publisher's GitHub releases: gyan.dev itself
# deletes a version as soon as the next one ships, which would break the pin.
$archiveName = "ffmpeg-$ffmpegVersion-essentials_build.zip"
$archiveUri = "https://github.com/GyanD/codexffmpeg/releases/download/$ffmpegVersion/$archiveName"
$downloadAttempts = 3
$retryDelaySeconds = 5

function Test-FFmpegAvailable {
    return (
        $null -ne (Get-Command ffmpeg.exe -ErrorAction SilentlyContinue) -and
        $null -ne (Get-Command ffprobe.exe -ErrorAction SilentlyContinue)
    )
}

function Invoke-DownloadWithRetry {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Uri,
        [Parameter(Mandatory = $true)]
        [string]$OutFile
    )

    for ($attempt = 1; $attempt -le $downloadAttempts; $attempt++) {
        try {
            Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing
            return
        }
        catch {
            Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
            if ($attempt -eq $downloadAttempts) { throw }
            Write-Warning "Download attempt $attempt of $downloadAttempts failed; retrying in $retryDelaySeconds seconds: $($_.Exception.Message)"
            Start-Sleep -Seconds $retryDelaySeconds
        }
    }
}

function Install-PinnedFFmpeg {
    $architecture = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
    if ($architecture -ne [System.Runtime.InteropServices.Architecture]::X64) {
        throw "The pinned FFmpeg build supports only Windows x64; detected $architecture"
    }

    $tempBase = if ([string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) {
        [System.IO.Path]::GetTempPath()
    } else {
        $env:RUNNER_TEMP
    }
    $installRoot = Join-Path $tempBase ("cua-ffmpeg-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $installRoot | Out-Null

    $archivePath = Join-Path $installRoot $archiveName
    Invoke-DownloadWithRetry -Uri $archiveUri -OutFile $archivePath
    $actualSha256 = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash
    if ($actualSha256 -ne $expectedSha256) {
        Remove-Item -LiteralPath $archivePath -Force
        throw "FFmpeg $ffmpegVersion checksum mismatch: expected $expectedSha256, received $actualSha256"
    }

    $expandedPath = Join-Path $installRoot "expanded"
    Expand-Archive -LiteralPath $archivePath -DestinationPath $expandedPath -Force
    $binPath = Join-Path $expandedPath "ffmpeg-$ffmpegVersion-essentials_build\bin"
    foreach ($toolName in @("ffmpeg.exe", "ffprobe.exe")) {
        if (-not (Test-Path -LiteralPath (Join-Path $binPath $toolName) -PathType Leaf)) {
            throw "The pinned FFmpeg $ffmpegVersion archive did not contain $toolName"
        }
    }

    $env:PATH = "$binPath;$($env:PATH)"
    if (-not [string]::IsNullOrWhiteSpace($env:GITHUB_PATH)) {
        Add-Content -LiteralPath $env:GITHUB_PATH -Value $binPath
    }
    Write-Host "Installed checksum-verified FFmpeg $ffmpegVersion"
}

if (-not (Test-FFmpegAvailable)) {
    Install-PinnedFFmpeg
}

foreach ($toolName in @("ffmpeg.exe", "ffprobe.exe")) {
    $tool = Get-Command $toolName -ErrorAction Stop
    Write-Host "Verified $toolName at $($tool.Source)"
    & $tool.Source -version
    if ($LASTEXITCODE -ne 0) {
        throw "$toolName -version failed with exit code $LASTEXITCODE"
    }
}
