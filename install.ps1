# Atrium Windows binary installer (no Administrator required).
#
# Stages atrium.exe into %LOCALAPPDATA%\atrium\bin. It does NOT configure
# components or install services. Then run the explicit elevated setup step:
#
#   & "$env:LOCALAPPDATA\atrium\bin\atrium.exe" setup
#
# Optional environment overrides:
#   ATRIUM_INSTALL_DIR   staging directory (default %LOCALAPPDATA%\atrium)
#   ATRIUM_BINARY        local exe path to install instead of downloading
#   ATRIUM_DOWNLOAD_URL  override binary download URL
param(
  [string]$InstallDir = "",
  [string]$BinaryUrl = ""
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
try {
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {}

if ($env:ATRIUM_INSTALL_DIR) { $InstallDir = $env:ATRIUM_INSTALL_DIR }
if ($env:ATRIUM_BINARY_URL) { $BinaryUrl = $env:ATRIUM_BINARY_URL }
if ($env:ATRIUM_DOWNLOAD_URL) { $BinaryUrl = $env:ATRIUM_DOWNLOAD_URL }
$baseRoot = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { $env:USERPROFILE }
if (-not $InstallDir) { $InstallDir = Join-Path $baseRoot "atrium" }
$InstallDir = [System.IO.Path]::GetFullPath($InstallDir)
$BinDir = Join-Path $InstallDir "bin"
$Exe = Join-Path $BinDir "atrium.exe"
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

$installed = $false
if ($env:ATRIUM_BINARY -and (Test-Path $env:ATRIUM_BINARY)) {
  Copy-Item -Force $env:ATRIUM_BINARY $Exe
  $installed = $true
  Write-Host "Installed $Exe (from $($env:ATRIUM_BINARY))"
}
if (-not $installed) {
  if (-not $BinaryUrl) {
    $BinaryUrl = "https://github.com/7e6i/atrium/releases/latest/download/atrium.exe"
  }
  Write-Host "Downloading Windows atrium build from $BinaryUrl"
  try {
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
      & $curl.Source --fail --location --show-error --connect-timeout 20 --max-time 300 --retry 2 --output $Exe $BinaryUrl
      if ($LASTEXITCODE -ne 0) { throw "curl exited $LASTEXITCODE" }
    } else {
      Invoke-WebRequest -UseBasicParsing -Uri $BinaryUrl -OutFile $Exe -TimeoutSec 300
    }
    if (-not (Test-Path $Exe) -or ((Get-Item $Exe).Length -le 0)) {
      throw "downloaded file is empty"
    }
    $installed = $true
    Write-Host "Installed $Exe"
  } catch {
    Remove-Item -Force $Exe -ErrorAction SilentlyContinue
    throw "Could not download the Windows Atrium binary ($BinaryUrl): $($_.Exception.Message)"
  }
}

$isElevated = $false
try {
  $isElevated = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
} catch {}
if ($isElevated) {
  Write-Host ""
  Write-Host "Now configure components and install the AtriumNode service:"
  Write-Host "  & `"$Exe`" setup"
} else {
  Write-Host ""
  Write-Host "Configure components and install system services from an elevated PowerShell:"
  Write-Host "  & `"$Exe`" setup"
}
