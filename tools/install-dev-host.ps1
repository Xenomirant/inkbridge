<#
.SYNOPSIS
  Installs a development build of the Inkbridge host for the current user (no admin).

.DESCRIPTION
  Copies target\release\inkbridge-host.exe (and inkbridge-hostw.exe, the
  same without a console window, for the background host) to
  %LOCALAPPDATA%\Programs\Inkbridge,
  adds that folder to the *user* PATH (so `inkbridge-host --pair` works in any
  new terminal) and creates Start Menu shortcuts. Stops a running copy first.
  Running from the install folder also keeps the build output unlocked, so
  `cargo build` works while the host runs.

.EXAMPLE
  cargo build --release -p ib-host --bins; .\tools\install-dev-host.ps1
#>
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$src = Join-Path $repo 'target\release\inkbridge-host.exe'
if (-not (Test-Path $src)) { throw "Build first: cargo build --release -p ib-host --bins ($src not found)" }

$dest = Join-Path $env:LOCALAPPDATA 'Programs\Inkbridge'
New-Item -ItemType Directory -Force -Path $dest | Out-Null
# Ask a running host to stop (it removes the extra screen), then make sure.
$installed = Join-Path $dest 'inkbridge-host.exe'
if (Test-Path $installed) { & $installed --stop | Out-Null }
Get-Process inkbridge-host, inkbridge-hostw -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
Copy-Item $src $installed -Force
$srcw = Join-Path $repo 'target\release\inkbridge-hostw.exe'
if (Test-Path $srcw) { Copy-Item $srcw (Join-Path $dest 'inkbridge-hostw.exe') -Force }

# User PATH only (HKCU), no admin rights needed.
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$parts = @($userPath -split ';' | Where-Object { $_ })
if ($parts -notcontains $dest) {
    [Environment]::SetEnvironmentVariable('Path', (($parts + $dest) -join ';'), 'User')
    "Added to user PATH: $dest (open a new terminal to use it)"
}

$menu = Join-Path ([Environment]::GetFolderPath('Programs')) 'Inkbridge'
New-Item -ItemType Directory -Force -Path $menu | Out-Null
$shell = New-Object -ComObject WScript.Shell
foreach ($s in @(@{ Name = 'Inkbridge.lnk'; Args = '' }, @{ Name = 'Inkbridge - pair a new tablet.lnk'; Args = '--pair' })) {
    $lnk = $shell.CreateShortcut((Join-Path $menu $s.Name))
    $lnk.TargetPath = Join-Path $dest 'inkbridge-host.exe'
    $lnk.Arguments = $s.Args
    $lnk.WorkingDirectory = $dest
    $lnk.Save()
}
"Installed: $(Join-Path $dest 'inkbridge-host.exe')"
