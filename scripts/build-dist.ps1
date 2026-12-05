param(
    [switch]$SkipBuild,
    [switch]$SkipInstaller
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

if (-not $SkipBuild) {
    cargo build --release
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
}

$ExePath = Join-Path $Root "target\release\AchlysSync.exe"
if (-not (Test-Path $ExePath)) {
    throw "Release binary not found at $ExePath"
}

$DistRoot = Join-Path $Root "dist\Achlys-Sync"
if (Test-Path $DistRoot) {
    Remove-Item $DistRoot -Recurse -Force
}

New-Item -ItemType Directory -Force -Path "$DistRoot\resources\adb", "$DistRoot\resources\ffmpeg" | Out-Null

Copy-Item $ExePath "$DistRoot\AchlysSync.exe" -Force
Copy-Item (Join-Path $Root "README.md") "$DistRoot\README.md" -Force

# Copy bundled ADB runtime
Copy-Item "$Root\resources\adb\adb.exe" "$DistRoot\resources\adb\" -Force
Copy-Item "$Root\resources\adb\AdbWinApi.dll" "$DistRoot\resources\adb\" -Force
Copy-Item "$Root\resources\adb\AdbWinUsbApi.dll" "$DistRoot\resources\adb\" -Force
Copy-Item "$Root\resources\adb\NOTICE.txt" "$DistRoot\resources\adb\" -Force

# Copy pinned scrcpy-server and its license
Copy-Item "$Root\resources\scrcpy-server" "$DistRoot\resources\scrcpy-server" -Force
if (Test-Path "$Root\resources\scrcpy-server.LICENSE.txt") {
    Copy-Item "$Root\resources\scrcpy-server.LICENSE.txt" "$DistRoot\resources\scrcpy-server.LICENSE.txt" -Force
}

# Copy only FFmpeg runtime DLLs used by Achlys Sync + license/notice files
$FfmpegRuntimeDlls = @("avcodec-63.dll", "avutil-61.dll", "swscale-10.dll", "swresample-7.dll")
foreach ($dll in $FfmpegRuntimeDlls) {
    $srcDll = "$Root\resources\ffmpeg\$dll"
    if (-not (Test-Path $srcDll)) {
        throw "Required FFmpeg runtime DLL missing: $srcDll"
    }
    Copy-Item $srcDll "$DistRoot\resources\ffmpeg\" -Force
}
Copy-Item "$Root\resources\ffmpeg\LICENSE" "$DistRoot\resources\ffmpeg\" -Force
Copy-Item "$Root\resources\ffmpeg\README.txt" "$DistRoot\resources\ffmpeg\" -Force

$CargoToml = Get-Content (Join-Path $Root "Cargo.toml") -Raw
$VersionMatch = [regex]::Match($CargoToml, '(?m)^version\s*=\s*"([^"]+)"')
if (-not $VersionMatch.Success) {
    throw "Could not parse package version from Cargo.toml"
}
$AppVersion = $VersionMatch.Groups[1].Value

$ZipPath = Join-Path $Root "dist\Achlys-Sync-$AppVersion-win64-portable.zip"
if (Test-Path $ZipPath) {
    Remove-Item $ZipPath -Force
}
Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $DistRoot,
    $ZipPath,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false
)
Write-Output "Portable zip ready: $ZipPath"

if (-not $SkipInstaller) {
    $IsccCandidates = @(
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe"
    )
    $Iscc = $IsccCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if ($Iscc) {
        & $Iscc (Join-Path $Root "packaging\installer.iss")
        if ($LASTEXITCODE -ne 0) {
            throw "Inno Setup compiler failed with exit code $LASTEXITCODE"
        }
        Write-Output "Windows installer ready in: $Root\dist\"
    } else {
        Write-Warning "Inno Setup 6 (ISCC.exe) not found; skipped .exe installer build."
    }
}
