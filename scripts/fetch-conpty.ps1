# Fetch the pinned Windows Terminal ConPTY host.
#
# The package is built and signed by the Windows Terminal release pipeline.
# We verify the package hash before extracting conpty.dll and OpenConsole.exe
# for one architecture and copying them next to a Teal build.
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

    # Include preview versions when selecting the latest version.
    [switch]$IncludePreview,

    # Explicit version for -Update.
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

$pinned = (Get-Content $versionFile -Raw).Trim()
if ($Check) {
    $latest = Get-LatestVersion ([bool]$IncludePreview)
    "pinned=$pinned latest=$latest"
    if ($latest -ne $pinned) {
        'update available: pwsh scripts/fetch-conpty.ps1 -Update'
    }
    return
}

if ($Update) {
    $targetVersion = if ($Version) { $Version.Trim() } else { Get-LatestVersion ([bool]$IncludePreview) }
} elseif ($Version) {
    throw '-Version is only valid with -Update; edit conpty.version or use -Update -Version <version>'
} else {
    $targetVersion = $pinned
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
if (!$Update) {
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
if ($Update) {
    "pinned $targetVersion in third_party/windows-terminal"
}
