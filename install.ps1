# Atrium Windows installer (PowerShell). Defaults to the system-wide
# AtriumNode Windows service (run elevated). If not elevated or -UserServices /
# ATRIUM_SERVICE_SCOPE=user is set, falls back to a per-user logon task.
# Re-run elevated with ATRIUM_SERVICE_SCOPE=system to install the service.
#
# Components:
#   client  - local key/crypto/sync + local UI (http://127.0.0.1:7360), default ON
#   storage - encrypted blob store sharing disk space, default ON
#   server  - control plane + coordinator + rqlite (advanced/admin), default OFF
#
#   $env:ATRIUM_CONTROL_URL="http://<mesh>:8080"
#   $env:ATRIUM_OWNER="alice"
#   $env:ATRIUM_LOCATION="desktop"
#   $env:ATRIUM_COMPONENTS="client,storage"   # optional
#   irm https://raw.githubusercontent.com/7e6i/atrium/main/install.ps1 | iex
#
# Interactive installs prompt for components. Selection is saved in
# %ProgramData%\atrium\components.json and can be changed later with
# `atrium.exe components enable|disable client|storage|server`; the AtriumNode
# Windows service supervises only enabled components.
param(
  [string]$ControlUrl = "__ATRIUM_CONTROL_URL__",
  [string]$BinaryUrl = "",
  [string]$InstallDir = "",
  [string]$TaskName = "AtriumNode",
  [string]$StorageDir = "",
  [string]$SyncDir = "",
  [double]$QuotaGb = 0.0,
  [string]$Location = "default",
  [string]$Owner = "default",
  [string]$JoinToken = "",
  [string]$Coordinator = "",
  [string]$AdvertiseUrl = "",
  [string]$RqliteVersion = "v10.10.2",
  [string]$Components = "",
  [string]$Preset = "",
  [string]$ServiceScope = "",
  [switch]$UserServices,
  [switch]$ForceRegister,
  [switch]$NoTask
)
$controlPlaceholder = "__ATRIUM_CONTROL_URL__"
if ($env:ATRIUM_CONTROL_URL) { $ControlUrl = $env:ATRIUM_CONTROL_URL }
if ($env:ATRIUM_INSTALL_DIR) { $InstallDir = $env:ATRIUM_INSTALL_DIR }
if ($env:ATRIUM_STORAGE_DIR) { $StorageDir = $env:ATRIUM_STORAGE_DIR }
if ($env:ATRIUM_STORAGE_GB) {
  $parsedGb = 0.0
  if ([double]::TryParse($env:ATRIUM_STORAGE_GB, [ref]$parsedGb)) { $QuotaGb = $parsedGb }
}
if ($null -ne $env:ATRIUM_SYNC_DIR) { $SyncDir = $env:ATRIUM_SYNC_DIR }
if ($env:ATRIUM_LOCATION) { $Location = $env:ATRIUM_LOCATION }
if ($env:ATRIUM_COORDINATOR_URL) { $Coordinator = $env:ATRIUM_COORDINATOR_URL }
if ($env:ATRIUM_JOIN_TOKEN) { $JoinToken = $env:ATRIUM_JOIN_TOKEN }
if ($env:ATRIUM_OWNER) { $Owner = $env:ATRIUM_OWNER }
if ($env:ATRIUM_BINARY_URL) { $BinaryUrl = $env:ATRIUM_BINARY_URL }
if ($env:ATRIUM_DOWNLOAD_URL) { $BinaryUrl = $env:ATRIUM_DOWNLOAD_URL }
if ($env:ATRIUM_RQLITE_VERSION) { $RqliteVersion = $env:ATRIUM_RQLITE_VERSION }
if ($env:ATRIUM_COMPONENTS) { $Components = $env:ATRIUM_COMPONENTS }
if ($env:ATRIUM_PRESET) { $Preset = $env:ATRIUM_PRESET }
if ($env:ATRIUM_SERVICE_SCOPE) { $ServiceScope = $env:ATRIUM_SERVICE_SCOPE }
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
try {
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {}
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($UserServices) { $ServiceScope = "user" }
if (-not $ServiceScope -or -not $ServiceScope.Trim()) { $ServiceScope = "system" }
$ServiceScope = $ServiceScope.Trim().ToLower()
if ($ServiceScope -notin @("system", "user")) {
  throw "unknown service scope '$ServiceScope' (expected system or user)"
}
if ($ServiceScope -eq "system" -and -not $isAdmin) {
  Write-Warning "System services require Administrator. Continuing with per-user services; re-run from an elevated PowerShell with ATRIUM_SERVICE_SCOPE=system to install the AtriumNode Windows service."
  $ServiceScope = "user"
}
$ControlUrl = $ControlUrl.TrimEnd("/")
if (-not $InstallDir) {
  if ($ServiceScope -eq "user") {
    $baseRoot = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { $env:USERPROFILE }
    $InstallDir = Join-Path $baseRoot "atrium"
  } else {
    $InstallDir = Join-Path $env:ProgramData "atrium"
  }
}
$InstallDir = [System.IO.Path]::GetFullPath($InstallDir)
$BinDir = Join-Path $InstallDir "bin"
$ConfigPath = Join-Path $InstallDir "node.json"
$ClientConfigPath = Join-Path $InstallDir "client.json"
$ClientKeyPath = Join-Path $InstallDir "client-key.json"
$ClientCacheDir = Join-Path $InstallDir "cache"
$StorageConfigPath = Join-Path $InstallDir "storage.json"
$ClientDevConfigPath = Join-Path $InstallDir "client-dev.json"
$ClientDevKeyPath = Join-Path $InstallDir "client-dev-key.json"
$ClientDevCacheDir = Join-Path $InstallDir "cache-dev"
$StorageDevConfigPath = Join-Path $InstallDir "storage-dev.json"
$NodeDevConfigPath = Join-Path $InstallDir "node-dev.json"
$ComponentsPath = Join-Path $InstallDir "components.json"
$LogDir = Join-Path $InstallDir "logs"
if (-not $StorageDir) { $StorageDir = Join-Path $InstallDir "data" }
$userHome = $env:USERPROFILE
if (-not $userHome) { $userHome = [Environment]::GetFolderPath("UserProfile") }
if (-not $SyncDir) { $SyncDir = Join-Path $userHome "Atrium" }
$Exe = Join-Path $BinDir "atrium.exe"
$DevExe = Join-Path $BinDir "atrium-dev.exe"
$RqlitedExe = Join-Path $BinDir "rqlited.exe"
$ServiceConfigPath = Join-Path $InstallDir "service.json"
$ServiceName = $TaskName
New-Item -ItemType Directory -Force -Path $InstallDir, $BinDir, $LogDir | Out-Null

# Migrate older scheduled tasks / stop existing service and processes.
foreach ($oldTask in @($TaskName, "${TaskName}Watchdog")) {
  if (Get-ScheduledTask -TaskName $oldTask -ErrorAction SilentlyContinue) {
    try { Stop-ScheduledTask -TaskName $oldTask -ErrorAction SilentlyContinue } catch {}
    try { Unregister-ScheduledTask -TaskName $oldTask -Confirm:$false -ErrorAction SilentlyContinue } catch {}
  }
}
if ($isAdmin -and (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)) {
  try { Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue } catch {}
  Start-Sleep -Milliseconds 800
  & sc.exe delete $ServiceName | Out-Null
  Start-Sleep -Milliseconds 800
}
try {
  $exeFull = [System.IO.Path]::GetFullPath($Exe)
  $binPrefix = [System.IO.Path]::GetFullPath($BinDir).TrimEnd('\') + '\'
  Get-CimInstance Win32_Process -Filter "Name LIKE 'atrium%.exe' OR Name = 'rqlited.exe'" -ErrorAction SilentlyContinue |
    Where-Object {
      $p = $_.ExecutablePath
      $p -and (([System.IO.Path]::GetFullPath($p) -ieq $exeFull) -or
               ([System.IO.Path]::GetFullPath($p).StartsWith($binPrefix, [System.StringComparison]::OrdinalIgnoreCase)))
    } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  Start-Sleep -Milliseconds 400
} catch {}

function Invoke-LocalHttp([string]$Url, [int]$TimeoutMs = 3000) {
  try {
    $req = [System.Net.HttpWebRequest]::Create($Url)
    $req.Proxy = $null
    $req.Timeout = $TimeoutMs
    $req.ReadWriteTimeout = $TimeoutMs
    $resp = $req.GetResponse()
    $code = [int]$resp.StatusCode
    $resp.Close()
    return $code
  } catch {
    return 0
  }
}
function Download-Atrium {
  $candidates = @()
  if ($BinaryUrl -and $BinaryUrl.Trim()) { $candidates += $BinaryUrl.Trim() }
  $candidates += "https://github.com/7e6i/atrium/releases/latest/download/atrium.exe"
  $errors = @()
  $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
  foreach ($url in $candidates) {
    try {
      Write-Host "Downloading $url"
      Remove-Item -Force $Exe -ErrorAction SilentlyContinue
      if ($curl) {
        & $curl.Source --fail --location --progress-bar --show-error `
          --connect-timeout 20 --max-time 300 --retry 2 --output $Exe $url
        if ($LASTEXITCODE -ne 0) { $errors += "$url : curl exited $LASTEXITCODE"; continue }
      } else {
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $Exe -TimeoutSec 300
      }
      if (-not (Test-Path $Exe) -or ((Get-Item $Exe).Length -le 0)) {
        $errors += "$url : empty download"; continue
      }
      $stream = [System.IO.File]::OpenRead($Exe)
      try { $b1 = $stream.ReadByte(); $b2 = $stream.ReadByte() } finally { $stream.Close() }
      if ($b1 -eq 0x4D -and $b2 -eq 0x5A) { return $true }
      $errors += "$url : downloaded file is not a Windows executable"
      Remove-Item -Force $Exe -ErrorAction SilentlyContinue
    } catch {
      $errors += "$url : $($_.Exception.Message)"
      Remove-Item -Force $Exe -ErrorAction SilentlyContinue
    }
  }
  foreach ($err in $errors) { Write-Warning $err }
  return $false
}
function Download-AtriumDev {
  if ($env:ATRIUM_BUILD_FROM_SOURCE -eq "1" -and (Test-Path $Exe)) {
    Copy-Item -Force $Exe $DevExe
    return $true
  }
  $candidates = @()
  if ($env:ATRIUM_DEV_BINARY_URL) { $candidates += $env:ATRIUM_DEV_BINARY_URL.Trim() }
  $candidates += "https://github.com/7e6i/atrium/releases/download/dev-latest/atrium.exe"
  $errors = @()
  $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
  foreach ($url in $candidates) {
    try {
      Write-Host "Downloading dev $url"
      Remove-Item -Force $DevExe -ErrorAction SilentlyContinue
      if ($curl) {
        & $curl.Source --fail --location --progress-bar --show-error `
          --connect-timeout 20 --max-time 300 --retry 2 --output $DevExe $url
        if ($LASTEXITCODE -ne 0) { $errors += "$url : curl exited $LASTEXITCODE"; continue }
      } else {
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $DevExe -TimeoutSec 300
      }
      if (-not (Test-Path $DevExe) -or ((Get-Item $DevExe).Length -le 0)) { $errors += "$url : empty download"; continue }
      $stream = [System.IO.File]::OpenRead($DevExe)
      try { $b1 = $stream.ReadByte(); $b2 = $stream.ReadByte() } finally { $stream.Close() }
      if ($b1 -eq 0x4D -and $b2 -eq 0x5A) { return $true }
      $errors += "$url : downloaded file is not a Windows executable"
      Remove-Item -Force $DevExe -ErrorAction SilentlyContinue
    } catch {
      $errors += "$url : $($_.Exception.Message)"
      Remove-Item -Force $DevExe -ErrorAction SilentlyContinue
    }
  }
  foreach ($err in $errors) { Write-Warning $err }
  return $false
}

function Download-Rqlite {
  if ((Test-Path $RqlitedExe) -and $env:ATRIUM_FORCE_RQLITE -ne "1") {
    Write-Host "Using existing $RqlitedExe"
    return $true
  }
  $url = "https://github.com/rqlite/rqlite/releases/download/$RqliteVersion/rqlite-$RqliteVersion-win64.zip"
  $zip = Join-Path $env:TEMP "rqlite-$RqliteVersion-win64.zip"
  $extract = Join-Path $env:TEMP "rqlite-$RqliteVersion-extract"
  try {
    Write-Host "Downloading rqlite $RqliteVersion"
    Remove-Item -Force $zip -ErrorAction SilentlyContinue
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
      & $curl.Source --fail --location --progress-bar --show-error `
        --connect-timeout 20 --max-time 300 --retry 2 --output $zip $url
      if ($LASTEXITCODE -ne 0) { throw "curl exited $LASTEXITCODE" }
    } else {
      Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $zip -TimeoutSec 300
    }
    if (Test-Path $extract) { Remove-Item -Recurse -Force $extract }
    Expand-Archive -Path $zip -DestinationPath $extract -Force
    $found = Get-ChildItem -Path $extract -Recurse -Filter "rqlited.exe" | Select-Object -First 1
    if (-not $found) { throw "rqlited.exe was not found inside $url" }
    Copy-Item -Force $found.FullName $RqlitedExe
    $cli = Get-ChildItem -Path $extract -Recurse -Filter "rqlite.exe" | Select-Object -First 1
    if ($cli) { Copy-Item -Force $cli.FullName (Join-Path $BinDir "rqlite.exe") }
    Remove-Item -Recurse -Force $extract -ErrorAction SilentlyContinue
    Remove-Item -Force $zip -ErrorAction SilentlyContinue
    Write-Host "Installed $RqlitedExe"
    return $true
  } catch {
    Write-Warning "Could not install rqlite: $($_.Exception.Message)"
    return $false
  }
}
function Ensure-WingetTool([string]$Command, [string]$WingetId) {
  if (Get-Command $Command -ErrorAction SilentlyContinue) { return }
  if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
    throw "$Command is required to build from source; install it (winget install --id $WingetId -e)."
  }
  Write-Host "Installing $WingetId with winget..."
  winget install --id $WingetId -e --source winget --accept-package-agreements --accept-source-agreements
  $env:Path = [Environment]::GetEnvironmentVariable("Path","Machine") + ";" + [Environment]::GetEnvironmentVariable("Path","User")
  if (-not (Get-Command $Command -ErrorAction SilentlyContinue)) {
    throw "$Command still not found after winget install; restart PowerShell and rerun."
  }
}
function Get-TailnetIP {
  $candidates = @()
  $cmd = Get-Command tailscale -ErrorAction SilentlyContinue
  if ($cmd) { $candidates += $cmd.Source }
  $candidates += "C:\Program Files\Tailscale\tailscale.exe"
  foreach ($ts in $candidates) {
    if (-not (Test-Path $ts)) { continue }
    try {
      $ip = (& $ts ip -4 2>$null | Select-Object -First 1)
      if ($ip) { return $ip.Trim() }
    } catch {}
  }
  return ""
}
function Ask-YesNo([string]$Question, [bool]$Default) {
  $suffix = if ($Default) { "[Y/n]" } else { "[y/N]" }
  try {
    $answer = Read-Host "$Question $suffix"
  } catch { return $Default }
  if ($null -eq $answer -or $answer.Trim() -eq "") { return $Default }
  return @("y","yes","1","true") -contains $answer.Trim().ToLower()
}

if (-not (Download-Atrium)) {
  if ($env:ATRIUM_BUILD_FROM_SOURCE -ne "1") {
    throw "Could not download the Windows Atrium binary. Check internet/proxy access to github.com and the mesh URL, then rerun. To build from source instead, set `$env:ATRIUM_BUILD_FROM_SOURCE='1' and run the installer again."
  }
  Write-Host "Prebuilt Windows binary unavailable; building from source..."
  Ensure-WingetTool "git" "Git.Git"
  if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (-not (Test-Path (Join-Path $cargoBin "cargo.exe"))) { Ensure-WingetTool "rustup" "Rustlang.Rustup" }
    $env:Path = "$cargoBin;$env:Path"
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
      $rustup = Join-Path $cargoBin "rustup.exe"
      if (Test-Path $rustup) { & $rustup default stable }
      $env:Path = "$cargoBin;$env:Path"
    }
  }
  if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw "cargo not found; install Rust from https://rustup.rs and rerun." }
  $srcDir = Join-Path $InstallDir "src"
  $repo = if ($env:ATRIUM_REPO) { $env:ATRIUM_REPO } else { "https://github.com/7e6i/atrium.git" }
  if (Test-Path (Join-Path $srcDir "Cargo.toml")) { git -C $srcDir pull --ff-only }
  else { git clone --depth 1 $repo $srcDir }
  Push-Location $srcDir
  try { cargo build --release --locked -p atrium } finally { Pop-Location }
  Copy-Item -Force (Join-Path $srcDir "target\release\atrium.exe") $Exe
}

# CLI component commands use these paths (also stored in client.json/server.json).
$env:ATRIUM_COMPONENTS_FILE = $ComponentsPath
$env:ATRIUM_CLIENT_CONFIG = $ClientConfigPath
$env:ATRIUM_CLIENT_KEY_FILE = $ClientKeyPath
$env:ATRIUM_CLIENT_CACHE_DIR = $ClientCacheDir
$env:ATRIUM_STORAGE_CONFIG = $StorageConfigPath
$env:ATRIUM_NODE_CONFIG = $ConfigPath
$env:ATRIUM_CLIENT_DEV_CONFIG = $ClientDevConfigPath
$env:ATRIUM_CLIENT_DEV_KEY_FILE = $ClientDevKeyPath
$env:ATRIUM_CLIENT_DEV_CACHE_DIR = $ClientDevCacheDir
$env:ATRIUM_STORAGE_DEV_CONFIG = $StorageDevConfigPath
$env:ATRIUM_NODE_DEV_CONFIG = $NodeDevConfigPath

# ------------------------------------------------------ component selection ----
$hasExisting = Test-Path $ComponentsPath
$selClient = $false; $selStorage = $false; $selServer = $false
$selClientDev = $false; $selStorageDev = $false; $selServerDev = $false; $selGui = $false
function Apply-ComponentName([string]$name) {
  switch ($name.Trim().ToLower()) {
    "client" { $script:selClient = $true }
    "storage" { $script:selStorage = $true }
    "server" { $script:selServer = $true }
    "gui" { $script:selGui = $true }
    "client-dev" { $script:selClientDev = $true }
    "storage-dev" { $script:selStorageDev = $true }
    "server-dev" { $script:selServerDev = $true }
    "" {}
    default { throw "unknown component '$name' (expected client, storage, server, client-dev, storage-dev, server-dev)" }
  }
}
function Apply-Preset([string]$presetName) {
  $p = $presetName.Trim().ToLower()
  switch ($p) {
    "server" { $script:selClient = $false; $script:selStorage = $true; $script:selServer = $true; $script:selGui = $false }
    "client" { $script:selClient = $true; $script:selStorage = $false; $script:selServer = $false; $script:selGui = $true }
    "laptop" { $script:selClient = $true; $script:selStorage = $false; $script:selServer = $false; $script:selGui = $true }
    "custom" { $script:selClient = $true; $script:selStorage = $true; $script:selServer = $false; $script:selGui = $true }
    default { throw "unknown preset '$presetName' (expected server, client or custom)" }
  }
}
if ($Components -and $Components.Trim()) {
  foreach ($c in ($Components -split ',')) { Apply-ComponentName $c }
} elseif ($Preset -and $Preset.Trim()) {
  Apply-Preset $Preset
} elseif ($hasExisting) {
  $current = (& $Exe components current 2>$null)
  foreach ($c in (($current -join ",") -split ',')) { Apply-ComponentName $c }
} else {
  $interactive = $false
  try { $interactive = [Environment]::UserInteractive -and -not [Console]::IsInputRedirected } catch { $interactive = $false }
  if ($interactive) {
    Write-Host ""
    Write-Host "Select Atrium components"
    Write-Host "`tSet up this machine as:"
    Write-Host "`t  1) Server - control plane + storage"
    Write-Host "`t  2) Client - local file sync + GUI"
    Write-Host "`t  3) Custom - choose components individually"
    $choice = (Read-Host "`tChoose a starting point [1/2/3] (default 2)").Trim().ToLower()
    switch ($choice) {
      "1" { $dClient = $false; $dStorage = $true; $dServer = $true }
      "server" { $dClient = $false; $dStorage = $true; $dServer = $true }
      "3" { $dClient = $true; $dStorage = $true; $dServer = $false }
      "custom" { $dClient = $true; $dStorage = $true; $dServer = $false }
      default { $dClient = $true; $dStorage = $false; $dServer = $false }
    }
    Write-Host "`tSee docs/components.md for more details."
    $selClient = Ask-YesNo "`tInstall Client (local file sync)?" $dClient
    $selStorage = Ask-YesNo "`tInstall Storage (share space with the mesh)?" $dStorage
    $selServer = Ask-YesNo "`tInstall Server (control plane/coordination)?" $dServer
    $selGui = Ask-YesNo "`tInstall GUI (management app)?" $selClient
    if (Ask-YesNo "`tInstall dev components (client-dev, storage-dev, server-dev)?" $false) {
      $selClientDev = $true; $selStorageDev = $true; $selServerDev = $true
    }
  } else {
    $selClient = $true; $selStorage = $true; $selServer = $false; $selGui = $true
  }
}

if ($selClientDev -or $selStorageDev -or $selServerDev) {
  if (-not (Download-AtriumDev)) {
    throw "Could not download the dev-channel atrium-dev.exe. Set ATRIUM_DEV_BINARY_URL or install it manually."
  }
  $env:ATRIUM_DEV_BIN = $DevExe
}

$hasControl = $ControlUrl -and $ControlUrl -ne $controlPlaceholder
$tsIp = Get-TailnetIP
if (-not $hasControl -and -not $selServer -and -not $selServerDev -and -not $hasExisting) {
  Write-Host "No ATRIUM_CONTROL_URL set; installed the binary only."
  Write-Host "Set ATRIUM_CONTROL_URL (and optionally ATRIUM_COMPONENTS) and rerun the installer to configure components."
  Write-Host "Binary: $Exe"
  return
}
if ($selServer -or $selServerDev) {
  if (-not (Download-Rqlite)) {
    throw "Could not download rqlite $RqliteVersion. Check internet/proxy access to github.com."
  }
}

if ($selServer) {
  $serverArgs = @("components", "enable", "server", "--listen", "0.0.0.0:7361",
    "--coord-listen", "0.0.0.0:7362", "--edge-bind", "0.0.0.0:80")
  if (Test-Path $ConfigPath) {
    $serverArgs += @("--config", $ConfigPath)
  } else {
    $serverArgs += @("--bootstrap", "--location", $Location, "--id", $env:COMPUTERNAME)
  }
  & $Exe @serverArgs
  if ($LASTEXITCODE -ne 0) { throw "atrium components enable server failed ($LASTEXITCODE)" }
} elseif ($hasExisting) {
  & $Exe components disable server 2>$null | Out-Null
}
if ($selServerDev) {
  $serverDevArgs = @("components", "enable", "server-dev", "--listen", "0.0.0.0:7461",
    "--coord-listen", "0.0.0.0:7462", "--edge-bind", "127.0.0.1:8080")
  if (Test-Path $NodeDevConfigPath) {
    $serverDevArgs += @("--config", $NodeDevConfigPath)
  } else {
    $serverDevArgs += @("--bootstrap", "--location", $Location, "--id", "$($env:COMPUTERNAME)-dev")
  }
  & $DevExe @serverDevArgs
  if ($LASTEXITCODE -ne 0) { throw "atrium components enable server-dev failed ($LASTEXITCODE)" }
} elseif ($hasExisting) {
  & $Exe components disable server-dev 2>$null | Out-Null
}

$coordUrl = if ($Coordinator) { $Coordinator.TrimEnd("/") }
  elseif ($hasControl) { $ControlUrl }
  elseif ($selServer) { "http://127.0.0.1:7362" } else { "" }
$clientServer = if ($hasControl) { $ControlUrl } elseif ($selServer) { "http://127.0.0.1:7361" } else { "http://127.0.0.1:7361" }

if ($selClient) {
  New-Item -ItemType Directory -Force -Path $SyncDir | Out-Null
  $clientArgs = @("components", "enable", "client", "--server", $clientServer,
    "--volume", $SyncDir, "--listen", "127.0.0.1:7360")
  if ($coordUrl) { $clientArgs += @("--coordinator", $coordUrl) }
  & $Exe @clientArgs
  if ($LASTEXITCODE -ne 0) { throw "atrium components enable client failed ($LASTEXITCODE)" }
} elseif ($hasExisting) {
  & $Exe components disable client 2>$null | Out-Null
}
if ($selClientDev) {
  $syncDirDev = Join-Path $userHome "Atrium-dev"
  New-Item -ItemType Directory -Force -Path $syncDirDev | Out-Null
  $clientDevServer = if ($hasControl) { $ControlUrl } elseif ($selServerDev) { "http://127.0.0.1:7461" } else { "http://127.0.0.1:7461" }
  $clientDevArgs = @("components", "enable", "client-dev", "--server", $clientDevServer,
    "--volume", $syncDirDev, "--listen", "127.0.0.1:7460")
  $coordDev = if ($Coordinator) { $Coordinator.TrimEnd("/") } elseif ($selServerDev) { "http://127.0.0.1:7462" } elseif ($hasControl) { $ControlUrl } else { "" }
  if ($coordDev) { $clientDevArgs += @("--coordinator", $coordDev) }
  & $DevExe @clientDevArgs
  if ($LASTEXITCODE -ne 0) { throw "atrium components enable client-dev failed ($LASTEXITCODE)" }
} elseif ($hasExisting) {
  & $Exe components disable client-dev 2>$null | Out-Null
}

if ($selStorage) {
  $storageGb = if ($QuotaGb -gt 0) { $QuotaGb } else { 100 }
  $interactiveStorage = $false
  try { $interactiveStorage = [Environment]::UserInteractive -and -not [Console]::IsInputRedirected } catch {}
  if (-not (Test-Path $StorageConfigPath) -and $interactiveStorage) {
    Write-Host "`tConfigure defaults (can change later). See docs/config.md for more details."
    $answer = Read-Host "`tStorage volume [$StorageDir]"
    if ($answer -and $answer.Trim()) { $StorageDir = $answer.Trim() }
    $answer = Read-Host "`tStorage capacity (GiB) [$storageGb]"
    if ($answer -and $answer.Trim()) {
      $parsedGb = 0.0
      if ([double]::TryParse($answer.Trim(), [ref]$parsedGb)) { $storageGb = $parsedGb }
    }
  }
  New-Item -ItemType Directory -Force -Path $StorageDir | Out-Null
  $storageBytes = [int64]($storageGb * 1024 * 1024 * 1024)
  $storageArgs = @("components", "enable", "storage", "--id", $env:COMPUTERNAME,
    "--coordinator", $coordUrl, "--owner", $Owner,
    "--volume", "$StorageDir=$storageBytes", "--location", $Location)
  if ($AdvertiseUrl) { $storageArgs += @("--advertise-url", $AdvertiseUrl) }
  if ($hasControl) { $storageArgs += @("--control", $ControlUrl) }
  elseif ($selServer) { $storageArgs += @("--control", "http://127.0.0.1:7361") }
  & $Exe @storageArgs
  if ($LASTEXITCODE -ne 0) { throw "atrium components enable storage failed ($LASTEXITCODE)" }
} elseif ($hasExisting) {
  & $Exe components disable storage 2>$null | Out-Null
}
if ($selStorageDev) {
  $storageDirDev = Join-Path $InstallDir "data-dev"
  New-Item -ItemType Directory -Force -Path $storageDirDev | Out-Null
  $storageDevBytes = [int64](10 * 1024 * 1024 * 1024)
  $coordDev = if ($Coordinator) { $Coordinator.TrimEnd("/") } elseif ($selServerDev) { "http://127.0.0.1:7462" } elseif ($hasControl) { $ControlUrl } else { "http://127.0.0.1:7462" }
  $storageDevArgs = @("components", "enable", "storage-dev", "--id", "$($env:COMPUTERNAME)-dev",
    "--coordinator", $coordDev, "--owner", $Owner,
    "--volume", "$storageDirDev=$storageDevBytes", "--location", $Location)
  if ($hasControl) { $storageDevArgs += @("--control", $ControlUrl) }
  elseif ($selServerDev) { $storageDevArgs += @("--control", "http://127.0.0.1:7461") }
  & $DevExe @storageDevArgs
  if ($LASTEXITCODE -ne 0) { throw "atrium components enable storage-dev failed ($LASTEXITCODE)" }
} elseif ($hasExisting) {
  & $Exe components disable storage-dev 2>$null | Out-Null
}

if ($selGui) {
  & $Exe components enable gui
  if ($LASTEXITCODE -ne 0) { throw "atrium components enable gui failed ($LASTEXITCODE)" }
} elseif ($hasExisting) {
  & $Exe components disable gui 2>$null | Out-Null
}

# Build service.json with child specs for every component. The supervisor
# consults components.json each loop, so enable/disable via the CLI takes
# effect without reinstalling the service.
if ($isAdmin) {
  try {
    foreach ($port in @(7360, 7361, 7362, 7363, 7460, 7461, 7462, 7463, 80, 8080, 8081, 4001, 4002, 4401, 4402)) {
      $ruleName = "Atrium node $port"
      if (-not (Get-NetFirewallRule -DisplayName $ruleName -ErrorAction SilentlyContinue)) {
        New-NetFirewallRule -DisplayName $ruleName -Direction Inbound -Protocol TCP -LocalPort $port -Action Allow | Out-Null
      }
    }
  } catch { Write-Warning "Could not create Atrium firewall rules: $($_.Exception.Message)" }
}

$children = @()
$children += [ordered]@{
  name = "client"; component = "client"; exe = $Exe
  args = @("client", "--config", $ClientConfigPath, "run")
}
$children += [ordered]@{
  name = "storage"; component = "storage"; exe = $Exe
  args = @("storage", "run", "--config", $StorageConfigPath)
}
$children += [ordered]@{
  name = "client-dev"; component = "client-dev"; exe = $DevExe
  args = @("client", "--config", $ClientDevConfigPath, "run")
}
$children += [ordered]@{
  name = "storage-dev"; component = "storage-dev"; exe = $DevExe
  args = @("storage", "run", "--config", $StorageDevConfigPath)
}
if (Test-Path $RqlitedExe) {
  $rqliteDataDir = Join-Path $InstallDir "data\rqlite"
  New-Item -ItemType Directory -Force -Path $rqliteDataDir | Out-Null
  $rqliteArgs = @(
    "-node-id", $env:COMPUTERNAME,
    "-http-addr", "0.0.0.0:4001",
    "-raft-addr", "0.0.0.0:4002",
    "-raft-heartbeat-timeout", "3s",
    "-raft-election-timeout", "5s",
    "-raft-commit-timeout", "500ms",
    "-raft-leader-lease-timeout", "2s"
  )
  if ($tsIp) { $rqliteArgs += @("-http-adv-addr", "${tsIp}:4001", "-raft-adv-addr", "${tsIp}:4002") }
  if ($hasControl -and $JoinToken) {
    $meshHost = ""
    try { $meshHost = ([Uri]$ControlUrl).Host } catch {}
    if ($meshHost) { $rqliteArgs += @("-join", "${meshHost}:4002", "-raft-non-voter") }
  }
  $rqliteArgs += $rqliteDataDir
  $children += [ordered]@{
    name = "rqlited"; component = "rqlited"; exe = $RqlitedExe; args = $rqliteArgs
  }
  $children += [ordered]@{
    name = "server"; component = "server"; exe = $Exe
    args = @("server", "--config", $ConfigPath, "run", "--listen", "0.0.0.0:7361",
             "--coord-listen", "0.0.0.0:7362", "--edge-bind", "0.0.0.0:80")
    env = [ordered]@{
      ATRIUM_RQLITE_URL = "http://127.0.0.1:4001"
      ATRIUM_MESH_INPROCESS = "1"
      ATRIUM_ZERO_TRUST = "1"
      ATRIUM_SERVER_ROLE = "1"
      ATRIUM_REPLICATION = "2"
    }
  }
  $rqliteDevDataDir = Join-Path $InstallDir "data-dev\rqlite"
  New-Item -ItemType Directory -Force -Path $rqliteDevDataDir | Out-Null
  $rqliteDevArgs = @(
    "-node-id", "$($env:COMPUTERNAME)-dev",
    "-http-addr", "0.0.0.0:4401",
    "-raft-addr", "0.0.0.0:4402",
    "-raft-heartbeat-timeout", "3s",
    "-raft-election-timeout", "5s",
    "-raft-commit-timeout", "500ms",
    "-raft-leader-lease-timeout", "2s"
  )
  if ($tsIp) { $rqliteDevArgs += @("-http-adv-addr", "${tsIp}:4401", "-raft-adv-addr", "${tsIp}:4402") }
  $rqliteDevArgs += $rqliteDevDataDir
  $children += [ordered]@{
    name = "rqlited-dev"; component = "rqlited-dev"; exe = $RqlitedExe; args = $rqliteDevArgs
  }
  $children += [ordered]@{
    name = "server-dev"; component = "server-dev"; exe = $DevExe
    args = @("server", "--config", $NodeDevConfigPath, "run", "--listen", "0.0.0.0:7461",
             "--coord-listen", "0.0.0.0:7462", "--edge-bind", "127.0.0.1:8080")
    env = [ordered]@{
      ATRIUM_RQLITE_URL = "http://127.0.0.1:4401"
      ATRIUM_MESH_INPROCESS = "1"
      ATRIUM_ZERO_TRUST = "1"
      ATRIUM_SERVER_ROLE = "1"
      ATRIUM_REPLICATION = "1"
    }
  }
}
$serviceConfig = [ordered]@{ log_dir = $LogDir; children = $children }
$serviceJson = $serviceConfig | ConvertTo-Json -Depth 8
[System.IO.File]::WriteAllText($ServiceConfigPath, $serviceJson, (New-Object System.Text.UTF8Encoding($false)))

$serviceInstalled = $false
if (-not $NoTask) {
  if ($ServiceScope -eq "system") {
    Write-Host "Installing Windows service '$ServiceName' (runs as SYSTEM at startup)..."
    New-Service -Name $ServiceName -BinaryPathName "`"$Exe`" service" `
      -DisplayName "Atrium Node" -StartupType Automatic | Out-Null
    & sc.exe description $ServiceName "Atrium components: client, storage, server" | Out-Null
    & sc.exe failure $ServiceName reset= 86400 actions= restart/5000/restart/5000/restart/5000 | Out-Null
    Start-Service -Name $ServiceName
  } else {
    Write-Host "Installing per-user startup task '$ServiceName' (runs 'atrium service --user' at logon)..."
    $currentUser = "$env:USERDOMAIN\$env:USERNAME"
    $action = New-ScheduledTaskAction -Execute $Exe -Argument "service --user" -WorkingDirectory $InstallDir
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $currentUser
    $principal = New-ScheduledTaskPrincipal -UserId $currentUser -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    Register-ScheduledTask -TaskName $ServiceName -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
    Start-ScheduledTask -TaskName $ServiceName
  }
  $serviceInstalled = $true
}

$uiPort = 0
if ($serviceInstalled) {
  Write-Host "Waiting for local components to come up..."
  $ports = @()
  if ($selClient) { $ports += 7360 }
  if ($selServer) { $ports += 7361 }
  if ($selClientDev) { $ports += 7460 }
  if ($selServerDev) { $ports += 7461 }
  if ($ports.Count -gt 0) {
    for ($i = 0; $i -lt 45; $i++) {
      foreach ($candidate in $ports) {
        if ((Invoke-LocalHttp "http://127.0.0.1:$candidate/" 2000) -gt 0) {
          $uiPort = $candidate
          break
        }
      }
      if ($uiPort -gt 0) { break }
      Start-Sleep -Seconds 2
    }
  }
}
Write-Host ""
Write-Host "Done."
& $Exe components status | ForEach-Object { Write-Host "  $_" }
if ($selClient) { Write-Host "  Client UI:    http://127.0.0.1:7360" }
if ($selServer) { Write-Host "  Server admin: http://127.0.0.1:7361" }
if ($selClientDev) { Write-Host "  Client-dev:   http://127.0.0.1:7460" }
if ($selServerDev) { Write-Host "  Server-dev:   http://127.0.0.1:7461" }
if ($selGui) { Write-Host "  GUI app:      Start Menu -> Atrium" }
Write-Host "  Binary:       $Exe"
Write-Host "  Components:   $ComponentsPath"
Write-Host "  Service file: $ServiceConfigPath"
if ($serviceInstalled) {
  if ($ServiceScope -eq "system") {
    Write-Host "  Service:      Get-Service -Name $ServiceName"
    Write-Host "  Restart:      Restart-Service -Name $ServiceName"
  } else {
    Write-Host "  User task:    Get-ScheduledTask -TaskName $ServiceName"
    Write-Host "  Restart:      Stop-ScheduledTask -TaskName $ServiceName; Start-ScheduledTask -TaskName $ServiceName"
    Write-Host "  System mode:  run from an elevated PowerShell with ATRIUM_SERVICE_SCOPE=system"
  }
  Write-Host "  Logs:         Get-Content `"$LogDir\service.log`" -Tail 60"
  if ($uiPort -eq 0 -and ($selClient -or $selServer)) {
    Write-Warning "The local UI did not respond yet. Check the service logs:"
    Write-Host "  Get-Content `"$LogDir\client.log`" -Tail 40"
    Write-Host "  Get-Content `"$LogDir\storage.log`" -Tail 40"
    Write-Host "  Get-Content `"$LogDir\server.log`" -Tail 40"
    Write-Host "  Get-Content `"$LogDir\rqlited.log`" -Tail 40"
  }
}
Write-Host "  Change components later: `"$Exe`" components enable|disable client|storage|server"
