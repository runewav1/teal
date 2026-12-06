# ============================================================================
# Teal Shell Integration for PowerShell (pwsh 7+ / Windows PowerShell 5.1+)
#
# Emits OSC 7 (cwd) and OSC 133 (prompt marks) so Teal can inherit the
# working directory on new splits/tabs. Based on Partty's PowerShell
# integration shape, adapted for Ghostty-style OSC 133 / OSC 7.
# ============================================================================

if ($Global:__TealState -and $Global:__TealState.Initialized) {
    return
}

$Global:__TealState = @{
    Initialized = $true
    OriginalPrompt = $null
    LastHistoryId = -1
    SeenPrompt = $false
    IsInExecution = $false
    HasPSReadLine = $false
    OriginalPSConsoleHostReadLine = $null
}

function __Teal-UriEncode-Path {
    param([string]$Path)
    if ([string]::IsNullOrEmpty($Path)) { return "" }
    $result = [System.Text.StringBuilder]::new($Path.Length * 2)
    foreach ($code in [System.Text.Encoding]::UTF8.GetBytes($Path)) {
        if (($code -ge 0x41 -and $code -le 0x5A) -or
            ($code -ge 0x61 -and $code -le 0x7A) -or
            ($code -ge 0x30 -and $code -le 0x39) -or
            $code -eq 0x2D -or $code -eq 0x2E -or
            $code -eq 0x5F -or $code -eq 0x7E -or
            $code -eq 0x3A -or $code -eq 0x2F) {
            [void]$result.Append([char]$code)
        }
        else {
            [void]$result.Append('%{0:x2}' -f $code)
        }
    }
    return $result.ToString()
}

function __Teal-Path-To-FileUri {
    param([string]$Path)
    if ([string]::IsNullOrEmpty($Path)) { return "" }
    $normalizedPath = $Path
    if ([IO.Path]::DirectorySeparatorChar -eq '\') {
        $normalizedPath = $Path.Replace('\', '/')
    }
    $encoded = __Teal-UriEncode-Path $normalizedPath
    if ($encoded.StartsWith('//')) {
        return "file:" + $encoded
    }
    if ($encoded -match '^[A-Za-z]:') {
        return "file:///" + $encoded
    }
    return "file:///" + $encoded.TrimStart('/')
}

function __Teal-Get-SafeCwd {
    try {
        $location = Get-Location
        if ($location.Provider.Name -eq 'FileSystem') {
            $path = $location.ProviderPath
            if ($path) {
                $path = [System.IO.Path]::GetFullPath($path)
            }
            return $path
        }
        return $null
    }
    catch {
        return $null
    }
}

function __Teal-Emit-OSC {
    param(
        [string]$Code,
        [string[]]$Params
    )
    $esc = [char]0x1b
    $bel = [char]0x07
    $payload = $Code
    if ($Params -and $Params.Count -gt 0) {
        $payload += ";" + ($Params -join ";")
    }
    [Console]::Write("${esc}]${payload}${bel}")
}

$Global:__TealState.OriginalPrompt = $function:Prompt

function Global:Prompt {
    $successState, $realExitCode = $?, $LASTEXITCODE
    $reportedExitCode = if (-not $successState) {
        if ($realExitCode -and $realExitCode -ne 0) { $realExitCode } else { 1 }
    } else {
        0
    }

    Set-StrictMode -Off
    $lastHistory = Get-History -Count 1 -ErrorAction SilentlyContinue
    $currentHistoryId = if ($lastHistory) { $lastHistory.Id } else { -1 }

    # OSC 133;D — command finished
    if ($Global:__TealState.SeenPrompt) {
        $wasExecuted = $Global:__TealState.IsInExecution -or
            (-not $Global:__TealState.HasPSReadLine -and $currentHistoryId -ne $Global:__TealState.LastHistoryId)
        if ($wasExecuted) {
            $Global:__TealState.IsInExecution = $false
            if ($currentHistoryId -eq $Global:__TealState.LastHistoryId) {
                __Teal-Emit-OSC "133" @("D")
            }
            else {
                __Teal-Emit-OSC "133" @("D", "$reportedExitCode")
            }
        }
    }

    # OSC 133;A — prompt start
    __Teal-Emit-OSC "133" @("A")

    if (-not $successState) {
        try { Write-Error "teal-internal" -ErrorAction SilentlyContinue 2>$null } catch {}
    }
    $global:LASTEXITCODE = $realExitCode

    $originalOutput = ""
    try {
        if ($Global:__TealState.OriginalPrompt) {
            $originalOutput = & $Global:__TealState.OriginalPrompt
        }
        else {
            $originalOutput = "PS $($executionContext.SessionState.Path.CurrentLocation)> "
        }
    }
    catch {
        $originalOutput = "PS> "
    }

    $cwd = __Teal-Get-SafeCwd
    $esc = [char]0x1b
    $bel = [char]0x07
    $result = $originalOutput
    if ($cwd) {
        $result += "${esc}]7;$(__Teal-Path-To-FileUri $cwd)${bel}"
    }
    $result += "${esc}]133;B${bel}"

    $Global:__TealState.LastHistoryId = $currentHistoryId
    $Global:__TealState.SeenPrompt = $true
    return $result
}

if (Get-Module -Name PSReadLine -ErrorAction SilentlyContinue) {
    $Global:__TealState.HasPSReadLine = $true
    $Global:__TealState.OriginalPSConsoleHostReadLine = $function:PSConsoleHostReadLine

    function Global:PSConsoleHostReadLine {
        $commandLine = $Global:__TealState.OriginalPSConsoleHostReadLine.Invoke()
        if (-not [string]::IsNullOrWhiteSpace($commandLine)) {
            $Global:__TealState.IsInExecution = $true
            __Teal-Emit-OSC "133" @("C")
        }
        return $commandLine
    }
}

$initialCwd = __Teal-Get-SafeCwd
if ($initialCwd) {
    __Teal-Emit-OSC "7" @("$(__Teal-Path-To-FileUri $initialCwd)")
}

$env:TEAL_SHELL_INTEGRATION = "1"
