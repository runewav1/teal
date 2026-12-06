# Fetch the Windows Terminal ConPTY host.
#
# The package is built and signed by the Windows Terminal release pipeline.
# By default the newest stable version is fetched for bundling; the pinned
# version in third_party/windows-terminal is used with -Pinned. Conpty.dll and
# OpenConsole.exe are extracted together with the Microsoft notices.
[CmdletBinding()]
param(
    [ValidateSet('x86', 'x64', 'arm64')]
    [string]$Architecture = 'x64',

    [ValidateSet('debug', 'release')]
    [string]$Profile = 'release',

    # Directory that receives conpty.dll and OpenConsole.exe. Defaults to
    # target/<Profile>. Relative paths are resolved from the repository root.
    [string]$Destination,

    # Print the pinned and latest versions without downloading anything.
    [switch]$Check,

    # Move the pin to the latest stable version (or -Version), then fetch.
    [switch]$Update,

    # Fetch the newest stable version without changing the pin.
    [switch]$Latest,

    # Use the pinned version in third_party/windows-terminal. This is the
    # default when neither -Latest nor -Update is passed.
    [switch]$Pinned,

    # Include preview versions when selecting the latest version.
    [switch]$IncludePreview,

    # Explicit version for -Update or -Latest.
    [string]$Version
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
if ($env:OS -ne 'Windows_NT') {
    throw 'fetch-conpty.ps1 only runs on Windows'
}

$repo = Split-Path $PSScriptRoot -Parent
$manifestDir = Join-Path $repo 'third_party/windows-terminal'
$versionFile = Join-Path $manifestDir 'conpty.version'
$hashFile = Join-Path $manifestDir 'conpty.sha256'
$packageId = 'Microsoft.Windows.Console.ConPTY'
$packagePath = $packageId.ToLowerInvariant()
$flat = "https://api.nuget.org/v3-flatcontainer/$packagePath"

function Get-LatestVersion([bool]$preview) {
    $index = Invoke-RestMethod "$flat/index.json"
    $versions = @($index.versions | Where-Object { $preview -or $_ -notmatch '-' })
    if ($versions.Count -eq 0) {
        throw "No versions found for $packageId"
    }
    if ($preview) {
        # The index is ordered oldest to newest; keep the newest entry.
        return $versions[-1]
    }
    return $versions | Sort-Object { [version]$_ } | Select-Object -Last 1
}

$pinnedVersion = (Get-Content $versionFile -Raw).Trim()
if ($Check) {
    $latestVersion = Get-LatestVersion ([bool]$IncludePreview)
    "pinned=$pinnedVersion latest=$latestVersion"
    if ($latestVersion -ne $pinnedVersion) {
        'update available: pwsh scripts/fetch-conpty.ps1 -Update'
    }
    return
}

if ($Latest -and $Update) {
    throw '-Latest and -Update are mutually exclusive; -Update already selects the latest version.'
}
if ($Pinned -and ($Latest -or $Update)) {
    throw '-Pinned cannot be combined with -Latest or -Update.'
}

if ($Latest) {
    $targetVersion = if ($Version) { $Version.Trim() } else { Get-LatestVersion ([bool]$IncludePreview) }
} elseif ($Update) {
    $targetVersion = if ($Version) { $Version.Trim() } else { Get-LatestVersion ([bool]$IncludePreview) }
} elseif ($Version) {
    throw '-Version requires -Latest or -Update; edit conpty.version to change the pin'
} else {
    $targetVersion = $pinnedVersion
}

$cache = Join-Path $repo "target/conpty-cache/$targetVersion"
$null = New-Item -ItemType Directory -Force $cache
$nupkg = Join-Path $cache "$packagePath.$targetVersion.nupkg"
if (!(Test-Path $nupkg)) {
    $url = "$flat/$targetVersion/$packagePath.$targetVersion.nupkg"
    $download = Join-Path $cache "$([guid]::NewGuid()).download"
    try {
        Invoke-WebRequest -Uri $url -OutFile $download -UseBasicParsing
        try {
            [IO.File]::Move($download, $nupkg)
        } catch [IO.IOException] {
            # Another build may have published the same cached package.
            if (!(Test-Path -LiteralPath $nupkg -PathType Leaf)) { throw }
        }
    } finally {
        if (Test-Path -LiteralPath $download) { Remove-Item -LiteralPath $download -Force }
    }
}

$actual = (Get-FileHash $nupkg -Algorithm SHA256).Hash.ToUpperInvariant()
if (!$Update -and !$Latest) {
    $expected = (Get-Content $hashFile -Raw).Trim().ToUpperInvariant()
    if ($actual -ne $expected) {
        throw "SHA256 mismatch for $packageId $targetVersion`nexpected $expected`nactual   $actual`nRemove '$nupkg' to retry the download."
    }
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
$dest = if ($Destination) { $Destination } else { Join-Path $repo "target/$Profile" }
if (![IO.Path]::IsPathRooted($dest)) {
    $dest = Join-Path $repo $dest
}
$archive = [IO.Compression.ZipFile]::OpenRead($nupkg)
try {
    $dll = $archive.GetEntry("runtimes/win-$Architecture/native/conpty.dll")
    $hostExe = $archive.GetEntry("build/native/runtimes/$Architecture/OpenConsole.exe")
    if (!$dll -or !$hostExe) {
        throw "Package $targetVersion does not contain $Architecture binaries"
    }
    $null = New-Item -ItemType Directory -Force $dest
    [IO.Compression.ZipFileExtensions]::ExtractToFile($dll, (Join-Path $dest 'conpty.dll'), $true)
    [IO.Compression.ZipFileExtensions]::ExtractToFile($hostExe, (Join-Path $dest 'OpenConsole.exe'), $true)
} finally {
    $archive.Dispose()
}

# Keep attribution with any directory that redistributes the binaries.
$noticeDir = Join-Path $dest 'third_party/windows-terminal'
$null = New-Item -ItemType Directory -Force $noticeDir
Copy-Item (Join-Path $manifestDir 'LICENSE') $noticeDir -Force
Copy-Item (Join-Path $manifestDir 'NOTICE.md') $noticeDir -Force

if ($Update) {
    Set-Content $versionFile $targetVersion
    Set-Content $hashFile $actual
}

$dllPath = Join-Path $dest 'conpty.dll'
$hostPath = Join-Path $dest 'OpenConsole.exe'
"$packageId $targetVersion ($Architecture) -> $dest"
"notices -> $noticeDir"
"conpty.dll      $((Get-FileHash $dllPath -Algorithm SHA256).Hash)"
"OpenConsole.exe $((Get-FileHash $hostPath -Algorithm SHA256).Hash)"
$signatures = @($dllPath, $hostPath) | ForEach-Object {
    $status = (Get-AuthenticodeSignature $_).Status
    "$([IO.Path]::GetFileName($_)) signature=$status"
}
$signatures
if ($Latest) {
    # A floating version has no pinned package hash, so the Microsoft
    # Authenticode signature is the integrity check.
    foreach ($path in @($dllPath, $hostPath)) {
        $status = (Get-AuthenticodeSignature $path).Status
        if ($status -ne 'Valid') {
            throw "Refusing to bundle $([IO.Path]::GetFileName($path)): Authenticode status is $status"
        }
    }
}
if ($Update) {
    "pinned $targetVersion in third_party/windows-terminal"
}
