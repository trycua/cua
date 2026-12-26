# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# Exercise the standalone installer against the Windows assets in v0.18.0.
$ErrorActionPreference = 'Stop'
$asset = 'https://github.com/trycua/cua/releases/download/cua-spacesd-v0.18.0/cua-spacesd-x86_64-pc-windows-msvc.exe'
$scratch = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$profileBefore = $env:USERPROFILE
$archBefore = $env:PROCESSOR_ARCHITECTURE

function Invoke-WebRequest {
  param([switch]$UseBasicParsing, [string]$Uri, [string]$OutFile)
  $requests.Add($Uri)
  if ($Uri -eq $asset) {
    Copy-Item $fixture $OutFile
  } elseif ($Uri -eq "$asset.sha256") {
    Set-Content -LiteralPath $OutFile -Value "$digest  cua-spacesd-x86_64-pc-windows-msvc.exe"
  } else {
    throw "Unexpected download on ${env:PROCESSOR_ARCHITECTURE}: $Uri"
  }
}

try {
  New-Item -ItemType Directory -Path $scratch | Out-Null
  $env:USERPROFILE = Join-Path $scratch 'profile'
  $fixture = Join-Path $scratch 'fixture.exe'
  Set-Content -LiteralPath $fixture -Value 'fixture'
  $digest = (Get-FileHash -LiteralPath $fixture -Algorithm SHA256).Hash
  foreach ($arch in 'ARM64', 'AMD64') {
    $env:PROCESSOR_ARCHITECTURE = $arch
    $requests = [Collections.Generic.List[string]]::new()
    $bin = Join-Path $scratch $arch
    & "$PSScriptRoot/../install.ps1" -Version 0.18.0 -InstallDir $bin -NoService
    if (($requests -join ' ') -cne "$asset $asset.sha256") {
      throw "Unexpected downloads on ${arch}: $requests"
    }
    if ((Get-FileHash -LiteralPath (Join-Path $bin 'cua-spacesd.exe') -Algorithm SHA256).Hash -ne $digest) {
      throw "Wrong binary installed on $arch"
    }
  }
} finally {
  $env:USERPROFILE = $profileBefore
  $env:PROCESSOR_ARCHITECTURE = $archBefore
  Remove-Item -LiteralPath $scratch -Recurse -Force
}
