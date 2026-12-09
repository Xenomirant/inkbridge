<#
.SYNOPSIS
  Builds the Windows installer of the Inkbridge app, with the command line
  host beside it (ADR-0016).

.DESCRIPTION
  Builds inkbridge-host.exe and the console-less inkbridge-hostw.exe,
  places them where Tauri bundles them, and builds the per-user NSIS
  installer (no admin). It installs to %LOCALAPPDATA%\Inkbridge, puts
  inkbridge-host on the user's PATH, and installs silently with /S.
  Needs the Tauri CLI: cargo install tauri-cli --locked

.EXAMPLE
  .\tools\build-desktop.ps1
  & 'apps\desktop\target\release\bundle\nsis\Inkbridge_0.1.0_x64-setup.exe' /S
#>
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot

function Invoke-Native([string]$what, [scriptblock]$run) {
    & $run
    if ($LASTEXITCODE -ne 0) { throw "$what failed ($LASTEXITCODE)" }
}

Push-Location $repo
try {
    Invoke-Native 'cargo build ib-host' { cargo build --release -p ib-host --bins }
    $triple = ((rustc -vV) | Select-String '^host: (.+)$').Matches[0].Groups[1].Value
    $bin = Join-Path $repo 'apps\desktop\binaries'
    New-Item -ItemType Directory -Force -Path $bin | Out-Null
    foreach ($name in 'inkbridge-host', 'inkbridge-hostw') {
        Copy-Item (Join-Path $repo "target\release\$name.exe") (Join-Path $bin "$name-$triple.exe") -Force
    }
    Set-Location (Join-Path $repo 'apps\desktop')
    Invoke-Native 'cargo tauri build' { cargo tauri build --bundles nsis --config sidecars.windows.json }
    Get-ChildItem (Join-Path $repo 'apps\desktop\target\release\bundle\nsis\*.exe') | ForEach-Object { "Built: $($_.FullName)" }
} finally {
    Pop-Location
}
