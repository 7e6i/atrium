# Atrium Windows binary installer (no Administrator required to stage).
#
# Stages atrium.exe in %LOCALAPPDATA%\atrium\bin, then asks for UAC elevation
# to run `atrium.exe setup`, which installs it to %ProgramData%\atrium\bin and
# registers the system-wide AtriumNode service.
# If elevation is cancelled or ATRIUM_SKIP_SETUP=1, run setup later from an
# elevated PowerShell:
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
if ($env:ATRIUM_SKIP_SETUP -eq "1") {
  Write-Host ""
  Write-Host "Configure components and install the AtriumNode service from an elevated PowerShell:"
  Write-Host "  & `"$Exe`" setup"
  return
}
if ($isElevated) {
  Write-Host ""
  Write-Host "Running setup..."
  & $Exe setup
  if ($LASTEXITCODE -ne 0) {
    Write-Warning "Setup exited with code $LASTEXITCODE."
    Write-Host "Run setup again from an elevated PowerShell:"
    Write-Host "  & `"$Exe`" setup"
  }
  return
}
Write-Host ""
Write-Host "Requesting Administrator elevation for setup..."
try {
  $proc = Start-Process -FilePath $Exe -ArgumentList @("setup") -Verb RunAs -PassThru -Wait
  if ($proc.ExitCode -ne 0) {
    Write-Warning "Setup exited with code $($proc.ExitCode)."
    Write-Host "Run setup again from an elevated PowerShell:"
    Write-Host "  & `"$Exe`" setup"
  }
} catch {
  Write-Warning "Setup was cancelled or could not be elevated: $($_.Exception.Message)"
  Write-Host "Run setup from an elevated PowerShell:"
  Write-Host "  & `"$Exe`" setup"
}
