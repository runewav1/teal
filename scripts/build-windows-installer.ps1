# Build Windows release packages without adding any files to Cargo's bin directory.
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')]
    [string[]]$Architecture = @('x64', 'arm64'),

    [ValidateSet('All', 'Setup', 'Scoop')]
    [string]$Format = 'All',

    [string]$OutputDirectory,

    # URL of the directory where the generated ZIPs will be hosted.
    [uri]$ScoopBaseUrl,

    # Project homepage for Scoop; defaults to the artifact directory URL.
    [uri]$Homepage,

    # Override compiler discovery for portable/CI installs.
    [string]$Iscc
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') {
    throw 'Windows packaging must run on Windows.'
}
if ($ScoopBaseUrl -and (!$ScoopBaseUrl.IsAbsoluteUri -or
        ($ScoopBaseUrl.Scheme -ne 'https' -and !($ScoopBaseUrl.Scheme -eq 'http' -and $ScoopBaseUrl.IsLoopback)) -or
        $ScoopBaseUrl.Query -or $ScoopBaseUrl.Fragment)) {
    throw '-ScoopBaseUrl must be an HTTPS directory URL (HTTP loopback is allowed for tests).'
}

$repo = Split-Path $PSScriptRoot -Parent
$setup = $Format -ne 'Scoop'
$scoop = $Format -ne 'Setup'
$targets = @{
    x64 = 'x86_64-pc-windows-msvc'
    arm64 = 'aarch64-pc-windows-msvc'
}
$scoopArchitectures = @{ x64 = '64bit'; arm64 = 'arm64' }
if ($setup) {
    if (!$Iscc) {
        $Iscc = (Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue |
            Select-Object -First 1).Source
    }
    if (!$Iscc) {
        $Iscc = @(${env:ProgramFiles(x86)}, $env:ProgramFiles, "$env:LOCALAPPDATA\Programs") |
            Where-Object { $_ } |
            ForEach-Object { "$_\Inno Setup 7\ISCC.exe"; "$_\Inno Setup 6\ISCC.exe" } |
            Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
            Select-Object -First 1
    }
    if (!$Iscc -or !(Test-Path -LiteralPath $Iscc -PathType Leaf)) {
        throw 'Inno Setup 6.3 or newer is required. Install it or pass -Iscc with the full path to ISCC.exe.'
    }
    $Iscc = (Resolve-Path -LiteralPath $Iscc).Path
}
if ($OutputDirectory) {
    $OutputDirectory = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
}
Add-Type -AssemblyName System.IO.Compression.FileSystem

$stage = $null
Push-Location $repo
try {
    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed ($LASTEXITCODE)" }
    $metadata = $metadata | ConvertFrom-Json
    $package = $metadata.packages | Where-Object { $_.name -eq 'teal' }
    $version = $package.version
    $targetDir = $metadata.target_directory
    if (!$OutputDirectory) { $OutputDirectory = Join-Path $targetDir 'windows-packages' }
    $null = New-Item -ItemType Directory -Force -Path $targetDir
    $stage = New-Item -ItemType Directory -Path (Join-Path $targetDir "teal-package-$([guid]::NewGuid())")
    $artifacts = New-Item -ItemType Directory -Path (Join-Path $stage.FullName 'artifacts')
    $manifests = @{
        'teal' = [ordered]@{}
        'teal-inbox' = [ordered]@{}
    }

    foreach ($arch in ($Architecture | ForEach-Object { $_.ToLowerInvariant() } | Select-Object -Unique)) {
        $target = $targets[$arch]
        cargo build --locked --release --bin teal --target $target
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed for $target ($LASTEXITCODE)" }

        $payload = New-Item -ItemType Directory -Path (Join-Path $stage.FullName $arch)
        Copy-Item -LiteralPath (Join-Path $targetDir "$target/release/teal.exe") -Destination $payload.FullName
        if ($scoop) {
            $inboxZip = Join-Path $artifacts.FullName "teal-inbox-$version-windows-$arch.zip"
            [IO.Compression.ZipFile]::CreateFromDirectory($payload.FullName, $inboxZip)
        }

        & "$PSScriptRoot/fetch-conpty.ps1" -Architecture $arch -Destination (Join-Path $payload.FullName 'teal-conpty') |
            Write-Host

        if ($setup) {
            & $Iscc "/DAppVersion=$version" "/DBuildArch=$arch" "/DStageDir=$($payload.FullName)" `
                "/O$($artifacts.FullName)" "/Fteal-$version-windows-$arch-setup" `
                (Join-Path $repo 'installer/windows/teal.iss')
            if ($LASTEXITCODE -ne 0) { throw "ISCC failed for $arch ($LASTEXITCODE)" }
        }

        if ($scoop) {
            $bundledZip = Join-Path $artifacts.FullName "teal-$version-windows-$arch.zip"
            [IO.Compression.ZipFile]::CreateFromDirectory($payload.FullName, $bundledZip)
            if ($ScoopBaseUrl) {
                $base = $ScoopBaseUrl.AbsoluteUri.TrimEnd('/')
                foreach ($variant in @{ teal = $bundledZip; 'teal-inbox' = $inboxZip }.GetEnumerator()) {
                    $manifests[$variant.Key][$scoopArchitectures[$arch]] = @{
                        url = "$base/$([IO.Path]::GetFileName($variant.Value))"
                        hash = (Get-FileHash -LiteralPath $variant.Value -Algorithm SHA256).Hash.ToLowerInvariant()
                    }
                }
            }
        }
    }

    if ($scoop -and $ScoopBaseUrl) {
        foreach ($name in @('teal', 'teal-inbox')) {
            $description = if ($name -eq 'teal') {
                "$($package.description) with OpenConsole and ConPTY"
            } else {
                "$($package.description) with the Windows inbox console host"
            }
            $manifest = [ordered]@{
                version = $version
                description = $description
                homepage = if ($Homepage) { $Homepage.AbsoluteUri } else { $ScoopBaseUrl.AbsoluteUri }
                license = $package.license
                architecture = $manifests[$name]
                bin = 'teal.exe'
                shortcuts = ,@('teal.exe', 'Teal')
            }
            $manifest | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $artifacts.FullName "$name.json") -Encoding utf8
        }
    }

    $null = New-Item -ItemType Directory -Force -Path $OutputDirectory
    Get-ChildItem -LiteralPath $artifacts.FullName -File | ForEach-Object {
        Move-Item -LiteralPath $_.FullName -Destination (Join-Path $OutputDirectory $_.Name) -Force
    }
    "Windows packages: $OutputDirectory"
}
finally {
    Pop-Location
    if ($stage) { Remove-Item -LiteralPath $stage.FullName -Recurse -Force }
}
