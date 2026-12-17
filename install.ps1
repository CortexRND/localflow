[CmdletBinding()]
param(
    [switch]$WithOllama,
    [switch]$NoOllama,
    [string]$OllamaModel = '',
    [switch]$NoLaunch,
    [switch]$Uninstall,
    [string]$Archive = '',
    [string]$Sha256 = '',
    [switch]$Help
)

$ErrorActionPreference = 'Stop'
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
}

# The release a default install downloads and verifies. Keep synchronized
# with package metadata and the other release launchers.
$LocalflowRelease = 'v0.2.7'
$LocalflowVersion = $LocalflowRelease -replace '^v', ''
$DefaultOllamaModel = 'qwen2.5:1.5b'
$PackageRootName = 'LocalFlow Preview'
$ManifestName = 'localflow-preview'
$PreviewSumsName = 'SHA256SUMS-gpui-preview'

# LOCALFLOW_RELEASE_BASE_URL is for testing only: it points the verified
# download at another copy of the release assets (e.g. a local HTTP server).
$releaseBaseUrl = $env:LOCALFLOW_RELEASE_BASE_URL
if ([string]::IsNullOrWhiteSpace($releaseBaseUrl)) {
    $releaseBaseUrl = "https://github.com/CortexRND/localflow/releases/download/$LocalflowRelease"
}
$releaseBaseUrl = $releaseBaseUrl.TrimEnd('/')

function Show-Help {
    @"
Usage: install.ps1 [-WithOllama] [-NoOllama] [-OllamaModel <tag>] [-NoLaunch] [-Uninstall] [-Archive <zip> [-Sha256 <file|digest>]] [-Help]

Install LocalFlow (native Rust GPUI desktop app, CLI and MCP server) on
Windows x64 into %LOCALAPPDATA%\Programs\LocalFlow.

Options:
  -WithOllama        Install and start Ollama and pull the cleanup model
  -NoOllama          Do not install or start Ollama
  -OllamaModel <tag> Ollama cleanup model to pull (default: $DefaultOllamaModel)
  -NoLaunch          Do not open LocalFlow after installation
  -Uninstall         Remove LocalFlow, its Start Menu shortcut and PATH entry
                     (user data in `$HOME\.localflow is kept)
  -Archive <zip>     Install a local LocalFlow-Preview-<ver>-windows-x86_64.zip
                     instead of downloading from the release
  -Sha256 <value>    Checksum file or 64-hex-digit SHA-256 for -Archive
                     (defaults to <Archive>.sha256)
  -Help              Show this help

Environment:
  LOCALFLOW_WITH_OLLAMA=1    Same as -WithOllama
  LOCALFLOW_NO_OLLAMA=1      Same as -NoOllama
  LOCALFLOW_OLLAMA_MODEL     Same as -OllamaModel
  LOCALFLOW_NO_LAUNCH=1      Same as -NoLaunch
  LOCALFLOW_HOME             Custom install directory (default %LOCALAPPDATA%\Programs\LocalFlow)
  LOCALFLOW_APP_ARCHIVE      Same as -Archive
  LOCALFLOW_REF              Unsupported for prebuilt Windows installs; pass -Archive for custom builds
  LOCALFLOW_RELEASE_BASE_URL Testing only: alternative URL for release assets
                             (LocalFlow-Preview-$LocalflowVersion-windows-x86_64.zip and $PreviewSumsName)

By default the installer downloads LocalFlow-Preview-$LocalflowVersion-windows-x86_64.zip
from the $LocalflowRelease GitHub release, verifies its SHA-256 against
$PreviewSumsName (and verifies every extracted file against MANIFEST.json),
installs lf-desktop.exe, lf.exe and localflow-mcp.exe into
%LOCALAPPDATA%\Programs\LocalFlow, creates a Start Menu shortcut and adds the
install folder to your user PATH.
"@ | Write-Host
}

if ($Help) {
    Show-Help
    return
}

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw "LocalFlow's Windows installer supports Windows only."
}

if ($env:LOCALFLOW_RUNTIME -eq 'python') {
    throw 'LOCALFLOW_RUNTIME=python has been retired; LocalFlow now ships as a pure-Rust application only.'
}
if ($env:LOCALFLOW_UI -eq 'legacy') {
    throw 'LOCALFLOW_UI=legacy has been retired; LocalFlow now ships the GPUI desktop app (lf-desktop) only.'
}

$useOllama = $false
if ($env:LOCALFLOW_WITH_OLLAMA -eq '1') { $useOllama = $true }
if ($env:LOCALFLOW_NO_OLLAMA -eq '1') { $useOllama = $false }
if ($WithOllama) { $useOllama = $true }
if ($NoOllama) { $useOllama = $false }

if ([string]::IsNullOrWhiteSpace($OllamaModel)) {
    $OllamaModel = if (-not [string]::IsNullOrWhiteSpace($env:LOCALFLOW_OLLAMA_MODEL)) {
        $env:LOCALFLOW_OLLAMA_MODEL
    } else {
        $DefaultOllamaModel
    }
}

$NoLaunch = $NoLaunch -or ($env:LOCALFLOW_NO_LAUNCH -eq '1')

if ([string]::IsNullOrWhiteSpace($Archive) -and -not [string]::IsNullOrWhiteSpace($env:LOCALFLOW_APP_ARCHIVE)) {
    $Archive = $env:LOCALFLOW_APP_ARCHIVE
}

$installDir = $env:LOCALFLOW_HOME
if ([string]::IsNullOrWhiteSpace($installDir)) {
    $localAppData = $env:LOCALAPPDATA
    if ([string]::IsNullOrWhiteSpace($localAppData)) {
        $localAppData = Join-Path $HOME 'AppData\Local'
    }
    $installDir = Join-Path $localAppData 'Programs\LocalFlow'
}

$startMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\LocalFlow'

function Test-OwnedLocalFlowDir {
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-Path -LiteralPath $Path)) {
        return $true
    }
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        return $false
    }
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) {
        return $false
    }
    $items = @(Get-ChildItem -LiteralPath $Path -Force)
    if ($items.Count -eq 0) {
        return $true
    }
    $manifestPath = Join-Path $Path 'MANIFEST.json'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        return $false
    }
    try {
        $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
        return ($manifest.name -eq $ManifestName) -and ($manifest.app -eq 'lf-desktop')
    } catch {
        return $false
    }
}

function Assert-OwnedInstallDir {
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-OwnedLocalFlowDir -Path $Path)) {
        throw "Install destination exists but is not a LocalFlow install: $Path"
    }
}

function Update-UserPath {
    param(
        [Parameter(Mandatory = $true)][string]$Directory,
        [Parameter(Mandatory = $true)][ValidateSet('Add', 'Remove')][string]$Action
    )

    if ($env:LOCALFLOW_SKIP_PATH -eq '1') {
        return
    }
    $normalized = $Directory.TrimEnd('\')
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @()
    if (-not [string]::IsNullOrWhiteSpace($current)) {
        $parts = @($current -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    }
    $exists = $false
    $filtered = @()
    foreach ($part in $parts) {
        if ([string]::Equals($part.TrimEnd('\'), $normalized, [StringComparison]::OrdinalIgnoreCase)) {
            $exists = $true
            if ($Action -eq 'Add') {
                $filtered += $part
            }
        } else {
            $filtered += $part
        }
    }
    if ($Action -eq 'Add' -and -not $exists) {
        $filtered += $normalized
        [Environment]::SetEnvironmentVariable('Path', ($filtered -join ';'), 'User')
        Write-Host "Added '$normalized' to your user PATH (open a new terminal to use lf and localflow-mcp)."
    } elseif ($Action -eq 'Remove' -and $exists) {
        [Environment]::SetEnvironmentVariable('Path', ($filtered -join ';'), 'User')
    }
}

function Stop-InstalledDesktop {
    param([Parameter(Mandatory = $true)][string]$Directory)

    if (-not (Test-Path -LiteralPath $Directory -PathType Container)) {
        return
    }
    $prefix = ([IO.Path]::GetFullPath($Directory)).TrimEnd('\') + '\'
    foreach ($proc in @(Get-Process -Name 'lf-desktop' -ErrorAction SilentlyContinue)) {
        try {
            if ($proc.Path -and $proc.Path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
                Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            }
        } catch {
        }
    }
}

if ($Uninstall) {
    Assert-OwnedInstallDir -Path $installDir
    Stop-InstalledDesktop -Directory $installDir
    $removed = $false
    if (Test-Path -LiteralPath $startMenuDir) {
        $smItem = Get-Item -LiteralPath $startMenuDir -Force
        if (-not ($smItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            Remove-Item -LiteralPath $startMenuDir -Recurse -Force
            $removed = $true
        }
    }
    Update-UserPath -Directory $installDir -Action Remove
    if (Test-Path -LiteralPath $installDir) {
        Remove-Item -LiteralPath $installDir -Recurse -Force
        $removed = $true
    }
    if ($removed) {
        Write-Host "Removed LocalFlow from $installDir. User data in $HOME\.localflow was kept."
    } else {
        Write-Host 'LocalFlow is not installed.'
    }
    return
}

if (-not [string]::IsNullOrWhiteSpace($env:LOCALFLOW_REF) -and [string]::IsNullOrWhiteSpace($Archive)) {
    throw "LOCALFLOW_REF is not supported for prebuilt Windows installs; build with scripts/build_gpui_package.sh and pass -Archive <zip> instead."
}

Assert-OwnedInstallDir -Path $installDir

function Get-ListedSha256 {
    param(
        [Parameter(Mandatory = $true)][string]$SumsPath,
        [Parameter(Mandatory = $true)][string]$Name
    )

    foreach ($line in Get-Content -LiteralPath $SumsPath -Encoding UTF8) {
        if ($line -match '^\s*([0-9A-Fa-f]{64})\s+\*?(.+?)\s*$' -and $Matches[2] -eq $Name) {
            return $Matches[1].ToLowerInvariant()
        }
    }
    return $null
}

function Assert-FileSha256 {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Expected,
        [Parameter(Mandatory = $true)][string]$Name
    )

    if ($Expected -notmatch '^[0-9A-Fa-f]{64}$') {
        throw "No valid SHA-256 digest for $Name."
    }
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $Expected.ToLowerInvariant()) {
        throw "SHA-256 mismatch for ${Name}: expected $($Expected.ToLowerInvariant()), got $actual."
    }
    Write-Host "Verified SHA-256 of $Name."
}

function Expand-SafePackageZip {
    param(
        [Parameter(Mandatory = $true)][string]$ZipPath,
        [Parameter(Mandatory = $true)][string]$DestinationRoot,
        [Parameter(Mandatory = $true)][string]$ExpectedTopDir
    )

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        if ($zip.Entries.Count -eq 0) {
            throw "Package archive is empty: $ZipPath"
        }
        $destFull = [IO.Path]::GetFullPath($DestinationRoot)
        if (-not $destFull.EndsWith([IO.Path]::DirectorySeparatorChar)) {
            $destFull += [IO.Path]::DirectorySeparatorChar
        }
        foreach ($entry in $zip.Entries) {
            $rel = $entry.FullName -replace '\\', '/'
            if ($rel.StartsWith('/') -or $rel -match '(^|/)\.\.(/|$)' -or $rel -match ':') {
                throw "Unsafe zip member path: $($entry.FullName)"
            }
            $trimmed = $rel.TrimEnd('/')
            if ($trimmed -ne $ExpectedTopDir -and -not $trimmed.StartsWith("$ExpectedTopDir/")) {
                throw "Unexpected zip member outside '$ExpectedTopDir': $($entry.FullName)"
            }
            $outPath = [IO.Path]::GetFullPath((Join-Path $DestinationRoot ($rel -replace '/', '\')))
            if (-not $outPath.StartsWith($destFull, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Zip member escapes destination directory: $($entry.FullName)"
            }
            if ($rel.EndsWith('/')) {
                New-Item -ItemType Directory -Path $outPath -Force | Out-Null
            } else {
                $parent = Split-Path -Parent $outPath
                if (-not (Test-Path -LiteralPath $parent)) {
                    New-Item -ItemType Directory -Path $parent -Force | Out-Null
                }
                $inStream = $entry.Open()
                try {
                    $outStream = [IO.File]::Open($outPath, [IO.FileMode]::Create, [IO.FileAccess]::Write)
                    try {
                        $inStream.CopyTo($outStream)
                    } finally {
                        $outStream.Dispose()
                    }
                } finally {
                    $inStream.Dispose()
                }
            }
        }
    } finally {
        $zip.Dispose()
    }
}

function Assert-PackageManifest {
    param(
        [Parameter(Mandatory = $true)][string]$Tree,
        [Parameter(Mandatory = $true)][string]$ExpectedVersion
    )

    $manifestPath = Join-Path $Tree 'MANIFEST.json'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        throw "Package has no MANIFEST.json in $Tree."
    }
    $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($manifest.name -ne $ManifestName -or $manifest.app -ne 'lf-desktop' -or
        $manifest.os -ne 'windows' -or $manifest.arch -ne 'x86_64' -or
        $manifest.version -ne $ExpectedVersion) {
        throw "MANIFEST.json does not describe LocalFlow $ExpectedVersion for windows-x86_64."
    }
    $listed = @{}
    foreach ($prop in $manifest.files.PSObject.Properties) {
        $listed[$prop.Name] = [string]$prop.Value
    }
    if ($listed.Count -eq 0) {
        throw 'MANIFEST.json lists no files.'
    }
    $actual = @{}
    $treePrefix = ([IO.Path]::GetFullPath($Tree)).TrimEnd('\') + '\'
    foreach ($file in Get-ChildItem -LiteralPath $Tree -Recurse -File) {
        if ($file.Name -eq 'MANIFEST.json' -and $file.DirectoryName -eq ([IO.Path]::GetFullPath($Tree)).TrimEnd('\')) {
            continue
        }
        $rel = $file.FullName.Substring($treePrefix.Length) -replace '\\', '/'
        $actual[$rel] = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    if ($listed.Count -ne $actual.Count) {
        throw "Package files do not match MANIFEST.json (expected $($listed.Count), found $($actual.Count))."
    }
    foreach ($key in $listed.Keys) {
        if (-not $actual.ContainsKey($key) -or $actual[$key] -ne $listed[$key].ToLowerInvariant()) {
            throw "Package file mismatch against MANIFEST.json: $key"
        }
    }
    $desktopExe = Join-Path $Tree 'lf-desktop.exe'
    if (-not (Test-Path -LiteralPath $desktopExe -PathType Leaf)) {
        throw 'Package is missing lf-desktop.exe.'
    }
}

$temporaryRoot = Join-Path ([IO.Path]::GetTempPath()) ('localflow-install-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $temporaryRoot | Out-Null
try {
    $zipPath = Join-Path $temporaryRoot 'package.zip'
    $assetName = ''
    $packageVersion = ''
    $expectedDigest = $null

    if (-not [string]::IsNullOrWhiteSpace($Archive)) {
        if (-not (Test-Path -LiteralPath $Archive -PathType Leaf)) {
            throw "Archive not found: $Archive"
        }
        $assetName = Split-Path -Leaf $Archive
        if ($assetName -notmatch '^LocalFlow-Preview-([0-9]+\.[0-9]+\.[0-9]+)-windows-x86_64\.zip$') {
            throw "Archive is not named LocalFlow-Preview-<ver>-windows-x86_64.zip: $assetName"
        }
        $packageVersion = $Matches[1]
        $shaSource = if (-not [string]::IsNullOrWhiteSpace($Sha256)) { $Sha256 } else { "$Archive.sha256" }
        if ($shaSource -match '^[0-9A-Fa-f]{64}$') {
            $expectedDigest = $shaSource.ToLowerInvariant()
        } elseif (Test-Path -LiteralPath $shaSource -PathType Leaf) {
            $expectedDigest = Get-ListedSha256 -SumsPath $shaSource -Name $assetName
        } else {
            throw "Refusing to install ${Archive}: checksum file not found at $shaSource."
        }
        Copy-Item -LiteralPath $Archive -Destination $zipPath
        Assert-FileSha256 -Path $zipPath -Expected $expectedDigest -Name $assetName
    } else {
        $packageVersion = $LocalflowVersion
        $assetName = "LocalFlow-Preview-$LocalflowVersion-windows-x86_64.zip"
        $archiveUrl = "$releaseBaseUrl/$assetName"
        $sumsPath = Join-Path $temporaryRoot $PreviewSumsName
        Write-Host "Downloading LocalFlow $LocalflowRelease for windows-x86_64..."
        try {
            Invoke-WebRequest -Uri "$releaseBaseUrl/$PreviewSumsName" -OutFile $sumsPath -UseBasicParsing
        } catch {
            Invoke-WebRequest -Uri "$releaseBaseUrl/SHA256SUMS" -OutFile $sumsPath -UseBasicParsing
        }
        Invoke-WebRequest -Uri $archiveUrl -OutFile $zipPath -UseBasicParsing
        $expectedDigest = Get-ListedSha256 -SumsPath $sumsPath -Name $assetName
        if (-not $expectedDigest) {
            throw "Checksum file has no valid entry for $assetName."
        }
        try {
            Assert-FileSha256 -Path $zipPath -Expected $expectedDigest -Name $assetName
        } catch {
            Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
            throw "Refusing to install: $archiveUrl failed checksum verification; the download was removed. $($_.Exception.Message)"
        }
    }

    $extractPath = Join-Path $temporaryRoot 'extract'
    New-Item -ItemType Directory -Path $extractPath | Out-Null
    Expand-SafePackageZip -ZipPath $zipPath -DestinationRoot $extractPath -ExpectedTopDir $PackageRootName
    $stagedTree = Join-Path $extractPath $PackageRootName
    if (-not (Test-Path -LiteralPath $stagedTree -PathType Container)) {
        throw "Archive did not unpack into '$PackageRootName'."
    }
    Assert-PackageManifest -Tree $stagedTree -ExpectedVersion $packageVersion

    # Same-volume transactional swap into $installDir (sibling backup avoids
    # cross-volume Move-Item failures when LOCALFLOW_HOME is not on %TEMP%'s drive).
    $parentDir = Split-Path -Parent $installDir
    if (-not [string]::IsNullOrWhiteSpace($parentDir) -and -not (Test-Path -LiteralPath $parentDir)) {
        New-Item -ItemType Directory -Path $parentDir -Force | Out-Null
    }
    $backupDir = $null
    try {
        Stop-InstalledDesktop -Directory $installDir
        if (Test-Path -LiteralPath $installDir) {
            $backupBase = if ([string]::IsNullOrWhiteSpace($parentDir)) { $temporaryRoot } else { $parentDir }
            $backupDir = Join-Path $backupBase ('.localflow-backup-' + [Guid]::NewGuid().ToString('N'))
            Move-Item -LiteralPath $installDir -Destination $backupDir
        }
        try {
            Copy-Item -LiteralPath $stagedTree -Destination $installDir -Recurse -Force
        } catch {
            if (Test-Path -LiteralPath $installDir) {
                Remove-Item -LiteralPath $installDir -Recurse -Force -ErrorAction SilentlyContinue
            }
            if ($backupDir -and (Test-Path -LiteralPath $backupDir)) {
                Move-Item -LiteralPath $backupDir -Destination $installDir -ErrorAction SilentlyContinue
                $backupDir = $null
            }
            throw "Could not install LocalFlow into ${installDir}; the previous state was restored. $($_.Exception.Message)"
        }
    } finally {
        if ($backupDir -and (Test-Path -LiteralPath $backupDir)) {
            Remove-Item -LiteralPath $backupDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
} finally {
    Remove-Item -LiteralPath $temporaryRoot -Recurse -Force -ErrorAction SilentlyContinue
}

# Start Menu shortcut
New-Item -ItemType Directory -Path $startMenuDir -Force | Out-Null
$shell = New-Object -ComObject WScript.Shell
$desktopExePath = Join-Path $installDir 'lf-desktop.exe'
$localFlowShortcut = $shell.CreateShortcut((Join-Path $startMenuDir 'LocalFlow.lnk'))
$localFlowShortcut.TargetPath = $desktopExePath
$localFlowShortcut.WorkingDirectory = $installDir
$localFlowShortcut.Save()

Update-UserPath -Directory $installDir -Action Add
Write-Host "Installed LocalFlow $packageVersion at $installDir."

if ($useOllama) {
    try {
        $ollama = Get-Command ollama -ErrorAction SilentlyContinue
        $ollamaPath = if ($ollama) { $ollama.Source } else { $null }
        if (-not $ollamaPath) {
            $winget = Get-Command winget -ErrorAction SilentlyContinue
            if ($winget) {
                & $winget.Source install -e --id Ollama.Ollama --accept-source-agreements --accept-package-agreements
                $ollama = Get-Command ollama -ErrorAction SilentlyContinue
                if ($ollama) {
                    $ollamaPath = $ollama.Source
                } else {
                    foreach ($candidatePath in @(
                        (Join-Path $env:LOCALAPPDATA 'Programs\Ollama\ollama.exe'),
                        (Join-Path $env:ProgramFiles 'Ollama\ollama.exe')
                    )) {
                        if (Test-Path -LiteralPath $candidatePath) {
                            $ollamaPath = $candidatePath
                            break
                        }
                    }
                }
            } else {
                Write-Warning 'Ollama is missing and winget is not available; skipping Ollama.'
            }
        }
        if ($ollamaPath) {
            $ollamaReady = $false
            try {
                $null = Invoke-RestMethod -Uri 'http://127.0.0.1:11434/api/tags' -TimeoutSec 2
                $ollamaReady = $true
            } catch {
                $ollamaReady = $false
            }
            if (-not $ollamaReady -and -not (Get-Process -Name 'ollama' -ErrorAction SilentlyContinue)) {
                Start-Process -FilePath $ollamaPath -ArgumentList 'serve' -WindowStyle Hidden
            }
            $sw = [Diagnostics.Stopwatch]::StartNew()
            while (-not $ollamaReady -and $sw.Elapsed.TotalSeconds -lt 30) {
                try {
                    $null = Invoke-RestMethod -Uri 'http://127.0.0.1:11434/api/tags' -TimeoutSec 1
                    $ollamaReady = $true
                } catch {
                    Start-Sleep -Milliseconds 500
                }
            }
            if ($ollamaReady) {
                & $ollamaPath pull $OllamaModel
            } else {
                Write-Warning 'Ollama did not become ready within 30 seconds; skipping model pull.'
            }
        }
    } catch {
        Write-Warning "Could not provision Ollama: $($_.Exception.Message). LocalFlow is installed anyway."
    }
}

if ($NoLaunch) {
    Write-Host 'Skipping launch.'
} else {
    Write-Host 'Opening LocalFlow...'
    Start-Process -FilePath $desktopExePath -WorkingDirectory $installDir
}
