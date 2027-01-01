# Prerequisites + environment logging for the Windows kernel158 relay.
# Binary-first installs with bounded retries; every tool version is logged
# because a setup step that passes only on runners that happen to
# preinstall a dependency is runner-dependent until proven otherwise.
param([switch]$CleanupOnly)

$ErrorActionPreference = "Continue"

function Log($msg) { Write-Host "[prereqs] $msg" }

if ($CleanupOnly) {
    # Best-effort disk cleanup, bounded by the step timeout in the
    # workflow (continue-on-error). Only bother when the workspace drive
    # is tight; the build tree + snapshot parts need roughly 80 GB.
    $drive = (Get-Item $env:GITHUB_WORKSPACE).PSDrive
    $freeGB = [math]::Round($drive.Free / 1GB, 1)
    Log "workspace drive $($drive.Name): free $freeGB GB"
    if ($freeGB -lt 80) {
        foreach ($p in @("C:\Android",
                         "C:\Program Files (x86)\Android",
                         "C:\hostedtoolcache\windows\Java_Temurin-Hotspot_jdk",
                         "C:\hostedtoolcache\windows\Ruby",
                         "C:\hostedtoolcache\windows\go")) {
            if (Test-Path $p) {
                Log "removing $p"
                Remove-Item $p -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
        $drive = (Get-Item $env:GITHUB_WORKSPACE).PSDrive
        Log "free after cleanup: $([math]::Round($drive.Free / 1GB, 1)) GB"
    }
    exit 0
}

# ---- environment log -------------------------------------------------
Log "OS: $([Environment]::OSVersion.VersionString)"
Get-PSDrive -PSProvider FileSystem | ForEach-Object {
    Log "drive $($_.Name): free $([math]::Round($_.Free / 1GB, 1)) GB / used $([math]::Round($_.Used / 1GB, 1)) GB"
}
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $vswhere) {
    & $vswhere -products * -prerelease -format json |
        ConvertFrom-Json | ForEach-Object {
            Log "VS: $($_.displayName) $($_.installationVersion) at $($_.installationPath)"
        }
} else {
    Log "WARN: vswhere.exe not found"
}
$sdkRoot = "${env:ProgramFiles(x86)}\Windows Kits\10\Include"
if (Test-Path $sdkRoot) {
    Log "Windows SDKs: $((Get-ChildItem $sdkRoot -Directory).Name -join ', ')"
} else {
    Log "WARN: Windows Kits include dir not found"
}
foreach ($tool in @("python", "git", "gh")) {
    $cmd = Get-Command $tool -ErrorAction SilentlyContinue
    if ($cmd) { Log "$tool`: $($cmd.Source)"; & $tool --version }
    else { Log "WARN: $tool not in PATH" }
}

# ---- long paths + git ------------------------------------------------
try {
    Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem" `
        -Name "LongPathsEnabled" -Value 1 -ErrorAction Stop
    Log "LongPathsEnabled=1"
} catch { Log "WARN: could not set LongPathsEnabled: $_" }
git config --global core.longpaths true
# NOTE: do NOT set core.autocrlf=false. clone.py feeds gsutil.patch to
# `git apply` via Python text-mode stdin, which becomes CRLF on Windows;
# it only applies to a CRLF (autocrlf=true, the runner default) checkout.

# ---- python3 alias + httplib2 (wrapper README requirement) -----------
$py = (Get-Command python -ErrorAction Stop).Source
$pyDir = Split-Path $py
if (-not (Test-Path (Join-Path $pyDir "python3.exe"))) {
    Copy-Item $py (Join-Path $pyDir "python3.exe")
    Log "created python3.exe alias in $pyDir"
}
python -m pip install --disable-pip-version-check "httplib2==0.22.0" "clang==21.1.7"
if ($LASTEXITCODE -ne 0) { throw "pip install httplib2/clang failed" }
python -c "import httplib2; print('httplib2', httplib2.__version__)"
python -c "import clang.cindex; print('clang bindings ok')"

# ---- 7-Zip (build.py finds it via registry; log + PATH for safety) ---
$sevenZip = $null
try {
    $sevenZip = (Get-ItemProperty "HKLM:\SOFTWARE\7-Zip" -ErrorAction Stop).Path
} catch { }
if ($sevenZip -and (Test-Path (Join-Path $sevenZip "7z.exe"))) {
    Log "7-Zip: $sevenZip"
    Add-Content $env:GITHUB_PATH $sevenZip
} elseif (Get-Command 7z -ErrorAction SilentlyContinue) {
    Log "7-Zip in PATH: $((Get-Command 7z).Source)"
} else {
    throw "7-Zip not found (registry or PATH); downloads unpack needs it"
}

# ---- zstd binary (snapshot compression) ------------------------------
$zstd = Get-Command zstd -ErrorAction SilentlyContinue
if ($zstd) {
    Log "zstd already present: $($zstd.Source)"
    zstd --version
} else {
    $url = "https://github.com/facebook/zstd/releases/download/v1.5.7/zstd-v1.5.7-win64.zip"
    $zip = Join-Path $env:RUNNER_TEMP "zstd.zip"
    $ok = $false
    foreach ($attempt in 1..3) {
        try {
            Invoke-WebRequest -Uri $url -OutFile $zip -TimeoutSec 120
            $ok = $true; break
        } catch {
            Log "zstd download failed (attempt $attempt): $_"
            Start-Sleep -Seconds 15
        }
    }
    if (-not $ok) { throw "zstd download failed after 3 attempts" }
    Expand-Archive $zip -DestinationPath "C:\zstd-bin" -Force
    $zstdExe = Get-ChildItem "C:\zstd-bin" -Recurse -Filter "zstd.exe" |
        Select-Object -First 1
    if (-not $zstdExe) { throw "zstd.exe not found after extract" }
    Add-Content $env:GITHUB_PATH $zstdExe.DirectoryName
    Log "zstd installed: $($zstdExe.FullName)"
    & $zstdExe.FullName --version
}

Log "prerequisites OK"
