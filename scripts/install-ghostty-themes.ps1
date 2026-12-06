#Requires -Version 7.3

param(
    # Defaults to the development resource directory. Installed builds can use
    # the resources directory next to teal.exe, or ~/.teal/themes for user
    # themes.
    [string]$ResourcesDir = $env:TEAL_RESOURCES_DIR
)

$ErrorActionPreference = 'Stop'
if (!$ResourcesDir) {
    # Cargo's debug and release binaries share this resource directory.
    $ResourcesDir = Join-Path $PSScriptRoot '../target/share/teal'
}
$ResourcesDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ResourcesDir)

# The iTerm2-Color-Schemes release pinned in Ghostty's build.zig.zon.
$url = 'https://deps.files.ghostty.org/ghostty-themes-release-20261123-150633-c7fd7a8.tgz'
$sha256 = '47D536E04F96A2063D34390D3D0A8F09AD5A579AA89ACFB7B41B331A7967C9BF'
$temp = [IO.Directory]::CreateTempSubdirectory('teal-themes-').FullName

try {
    $archive = Join-Path $temp 'themes.tgz'
    Invoke-WebRequest -Uri $url -OutFile $archive
    if ((Get-FileHash -LiteralPath $archive).Hash -ne $sha256) {
        throw 'The Ghostty theme archive did not match the expected SHA-256.'
    }

    $staged = [IO.Directory]::CreateDirectory((Join-Path $temp 'themes'))
    $file = [IO.File]::OpenRead($archive)
    $gzip = [IO.Compression.GZipStream]::new($file, [IO.Compression.CompressionMode]::Decompress)
    $tar = [System.Formats.Tar.TarReader]::new($gzip, $false)
    try {
        while ($null -ne ($entry = $tar.GetNextEntry())) {
            if ($entry.Name -eq 'ghostty/' -and $entry.EntryType -eq 'Directory') {
                continue
            }
            if ($entry.EntryType -notin @('RegularFile', 'V7RegularFile') -or
                $entry.Name -cnotmatch '^ghostty/([^/\\<>\"|?*\x00-\x1f]+)$') {
                throw "Unexpected theme archive entry: $($entry.Name)"
            }
            # ':' is reserved in Windows filenames and in Teal's theme syntax.
            $name = $Matches[1].Replace(':', [char]0xFF1A)
            $entry.ExtractToFile((Join-Path $staged.FullName $name), $false)
        }
    } finally {
        $tar.Dispose()
    }

    $destination = [IO.Directory]::CreateDirectory((Join-Path $ResourcesDir 'themes'))
    $installed = 0
    $kept = 0
    foreach ($theme in $staged.EnumerateFiles()) {
        $path = Join-Path $destination.FullName $theme.Name
        if ([IO.File]::Exists($path)) {
            $kept++
            continue
        }
        $theme.CopyTo($path) | Out-Null
        $installed++
    }
    Write-Output "Installed $installed Ghostty themes and kept $kept existing files in $($destination.FullName)"
} finally {
    [IO.Directory]::Delete($temp, $true)
}
