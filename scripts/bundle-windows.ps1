#Requires -Version 7.3
<#
.SYNOPSIS
Build and bundle Teal for Windows.

.DESCRIPTION
Builds teal.exe, fetches the Windows Terminal ConPTY host (conpty.dll and
OpenConsole.exe), and writes a flat ZIP containing all three plus the
Microsoft notices. With -ScoopBaseUrl a Scoop manifest is written next to the
ZIP with the hashes already filled in.

.EXAMPLE
pwsh scripts/bundle-windows.ps1

.EXAMPLE
pwsh scripts/bundle-windows.ps1 -Architecture x64,arm64 `
    -ScoopBaseUrl 'https://github.com/runewav1/teal/releases/download/v0.1.0/' `
    -Homepage 'https://github.com/runewav1/teal'
#>
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')]
    [string[]]$Architecture,

    # Directory that receives the ZIPs and optional manifest. Defaults to dist/.
    [string]$OutputDirectory,

    # Fetch this ConPTY version instead of the newest stable one.
    [string]$ConptyVersion,

    # Use the version pinned in third_party/windows-terminal instead of latest.
    [switch]$Pinned,

    # Reuse target/<triple>/release/teal.exe instead of running cargo.
    [switch]$NoBuild,

    # Directory URL where the ZIPs will be hosted. Emits teal.json when set.
    [uri]$ScoopBaseUrl,

    [uri]$Homepage = 'https://github.com/runewav1/teal'
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') {
    throw 'Windows bundles must be built on Windows.'
}

$repo = Split-Path $PSScriptRoot -Parent
if (!$OutputDirectory) {
    $OutputDirectory = Join-Path $repo 'dist'
}
$OutputDirectory = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
if ($ScoopBaseUrl -and (!$ScoopBaseUrl.IsAbsoluteUri -or $ScoopBaseUrl.Query -or $ScoopBaseUrl.Fragment)) {
    throw '-ScoopBaseUrl must be an absolute directory URL without a query or fragment.'
}

$targets = @{ x64 = 'x86_64-pc-windows-msvc'; arm64 = 'aarch64-pc-windows-msvc' }
$scoopArchitectures = @{ x64 = '64bit'; arm64 = 'arm64' }
$hostArch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
if (!$Architecture) {
    $Architecture = @($hostArch)
}

$repoUrl = $Homepage.AbsoluteUri.TrimEnd('/')
$isGithub = $ScoopBaseUrl -and
    $repoUrl -match '^https://github\.com/[^/]+/[^/]+$' -and
    $ScoopBaseUrl.AbsoluteUri -match '/releases/download/'
$autoupdateBase = $repoUrl + '/releases/download/v$version'

Add-Type -AssemblyName System.IO.Compression.FileSystem

Push-Location $repo
try {
    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed ($LASTEXITCODE)" }
    $metadata = $metadata | ConvertFrom-Json
    $package = $metadata.packages | Where-Object { $_.name -eq 'teal' }
    $version = $package.version
    if (!$version) { throw 'Could not read the teal package version.' }
    $targetDir = $metadata.target_directory

    $null = New-Item -ItemType Directory -Force $OutputDirectory
    $manifestArchitectures = [ordered]@{}
    $autoupdateArchitectures = [ordered]@{}

    foreach ($arch in ($Architecture | ForEach-Object { $_.ToLowerInvariant() } | Select-Object -Unique)) {
        $target = $targets[$arch]
        if (!$target) { throw "Unsupported architecture: $arch" }

        $native = $arch -eq $hostArch
        if (!$NoBuild) {
            Write-Host "Building teal for $arch..."
            if ($native) {
                cargo build --locked --release --bin teal
            } else {
                cargo build --locked --release --bin teal --target $target
            }
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed for $arch ($LASTEXITCODE)" }
        }

        $exe = if ($native) {
            Join-Path $targetDir 'release/teal.exe'
        } else {
            Join-Path $targetDir "$target/release/teal.exe"
        }
        if (!(Test-Path -LiteralPath $exe -PathType Leaf)) {
            throw "Missing $exe; run without -NoBuild or build that target first."
        }

        $stage = Join-Path $targetDir "teal-bundle/$arch"
        if (Test-Path -LiteralPath $stage) {
            Remove-Item -LiteralPath $stage -Recurse -Force
        }
        $null = New-Item -ItemType Directory -Force $stage
        Copy-Item -LiteralPath $exe -Destination $stage
        # The empty resources/ directory lets Scoop's nested persist create
        # resources/cache without any pre-install hook.
        $null = New-Item -ItemType Directory -Force (Join-Path $stage 'resources')

        $fetchArgs = @{ Architecture = $arch; Destination = $stage }
        if ($Pinned) {
            # fetch-conpty.ps1 defaults to the pin.
        } elseif ($ConptyVersion) {
            $fetchArgs.Latest = $true
            $fetchArgs.Version = $ConptyVersion
        } else {
            $fetchArgs.Latest = $true
        }
        & (Join-Path $PSScriptRoot 'fetch-conpty.ps1') @fetchArgs | Write-Host

        $zip = Join-Path $OutputDirectory "teal-$version-windows-$arch.zip"
        if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
        [IO.Compression.ZipFile]::CreateFromDirectory(
            $stage,
            $zip,
            [IO.Compression.CompressionLevel]::Optimal,
            $false
        )
        Write-Host "Bundled $(Split-Path $zip -Leaf)"

        if ($ScoopBaseUrl) {
            $base = $ScoopBaseUrl.AbsoluteUri.TrimEnd('/')
            $manifestArchitectures[$scoopArchitectures[$arch]] = @{
                url = "$base/$([IO.Path]::GetFileName($zip))"
                hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
            }
            if ($isGithub) {
                $autoupdateArchitectures[$scoopArchitectures[$arch]] = @{
                    url = $autoupdateBase + '/teal-$version-windows-' + $arch + '.zip'
                }
            }
        }
    }

    if ($ScoopBaseUrl) {
        # The executable and resources live under Scoop's own app directory.
        # Teal creates ~/.teal for config/themes on first launch, so uninstall
        # and update leave user data alone without any hook scripts.
        $manifest = [ordered]@{
            version = $version
            description = $package.description
            homepage = $Homepage.AbsoluteUri
            license = $package.license
            notes = 'Config: ~/.teal/config | Themes: ~/.teal/themes (kept on uninstall)'
            architecture = $manifestArchitectures
            bin = 'teal.exe'
            shortcuts = @(, @('teal.exe', 'Teal'))
            persist = 'resources/cache'
        }
        if ($isGithub) {
            $manifest.checkver = @{ github = $repoUrl }
            $manifest.autoupdate = [ordered]@{ architecture = $autoupdateArchitectures }
        } else {
            Write-Warning 'Homepage is not a GitHub repository; omitting checkver/autoupdate.'
        }
        $manifestPath = Join-Path $OutputDirectory 'teal.json'
        $manifest | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $manifestPath -Encoding utf8
        Write-Host "Wrote $(Split-Path $manifestPath -Leaf)"
    }

    Write-Host "Windows bundles: $OutputDirectory"
}
finally {
    Pop-Location
}
