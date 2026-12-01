# ============================================================================
# Mina Shell Integration for PowerShell (pwsh 7+ / Windows PowerShell 5.1+)
#
# Emits OSC 7 (cwd) and OSC 133 (prompt marks) so Mina can inherit the
# working directory on new splits/tabs. Based on Partty's PowerShell
# integration shape, adapted for Ghostty-style OSC 133 / OSC 7.
# ============================================================================

if ($Global:__MinaState -and $Global:__MinaState.Initialized) {
    return
}

$Global:__MinaState = @{
    Initialized = $true
    OriginalPrompt = $null
    LastHistoryId = -1
    IsInExecution = $false
    HasPSReadLine = $false
    OriginalPSConsoleHostReadLine = $null
}

function __Mina-UriEncode-Path {
    param([string]$Path)
    if ([string]::IsNullOrEmpty($Path)) { return "" }
    $result = [System.Text.StringBuilder]::new($Path.Length * 2)
    foreach ($ch in $Path.ToCharArray()) {
        $code = [int]$ch
        if (($code -ge 0x41 -and $code -le 0x5A) -or
            ($code -ge 0x61 -and $code -le 0x7A) -or
            ($code -ge 0x30 -and $code -le 0x39) -or
            $code -eq 0x2D -or $code -eq 0x2E -or
            $code -eq 0x5F -or $code -eq 0x7E -or
            $code -eq 0x3A -or $code -eq 0x2F) {
            [void]$result.Append($ch)
        }
        else {
            [void]$result.Append('%{0:x2}' -f $code)
        }
    }
    return $result.ToString()
}

function __Mina-Path-To-FileUri {
    param([string]$Path)
    if ([string]::IsNullOrEmpty($Path)) { return "" }
    $normalizedPath = $Path.Replace('\', '/')
    $encoded = __Mina-UriEncode-Path $normalizedPath
    if ($encoded.StartsWith('//')) {
        return "file:" + $encoded
    }
    if ($encoded -match '^[A-Za-z]:') {
        return "file:///" + $encoded
    }
    return "file:///" + $encoded.TrimStart('/')
}

function __Mina-Get-SafeCwd {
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

function __Mina-Emit-OSC {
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

$Global:__MinaState.OriginalPrompt = $function:Prompt

function Global:Prompt {
    $realExitCode = $LASTEXITCODE
    $successState = $?
    $reportedExitCode = if (-not $successState) {
        if ($realExitCode -and $realExitCode -ne 0) { $realExitCode } else { 1 }
    } else {
        if ($realExitCode) { $realExitCode } else { 0 }
    }

    Set-StrictMode -Off
    $lastHistory = Get-History -Count 1 -ErrorAction SilentlyContinue
    $currentHistoryId = if ($lastHistory) { $lastHistory.Id } else { -1 }

    # OSC 133;D — command finished
    if ($Global:__MinaState.LastHistoryId -ne -1) {
        $wasExecuted = $Global:__MinaState.IsInExecution -or (-not $Global:__MinaState.HasPSReadLine)
        if ($wasExecuted) {
            $Global:__MinaState.IsInExecution = $false
            if ($currentHistoryId -eq $Global:__MinaState.LastHistoryId) {
                __Mina-Emit-OSC "133" @("D")
            }
            else {
                __Mina-Emit-OSC "133" @("D", "$reportedExitCode")
            }
        }
    }

    # OSC 133;A — prompt start
    __Mina-Emit-OSC "133" @("A")

    if (-not $successState) {
        try { Write-Error "mina-internal" -ErrorAction SilentlyContinue 2>$null } catch {}
    }
    $global:LASTEXITCODE = $realExitCode

    $originalOutput = ""
    try {
        if ($Global:__MinaState.OriginalPrompt) {
            $originalOutput = & $Global:__MinaState.OriginalPrompt
        }
        else {
            $originalOutput = "PS $($executionContext.SessionState.Path.CurrentLocation)> "
        }
    }
    catch {
        $originalOutput = "PS> "
    }

    $cwd = __Mina-Get-SafeCwd
    $esc = [char]0x1b
    $bel = [char]0x07
    $result = $originalOutput
    if ($cwd) {
        $result += "${esc}]7;$(__Mina-Path-To-FileUri $cwd)${bel}"
    }
    $result += "${esc}]133;B${bel}"

    $Global:__MinaState.LastHistoryId = $currentHistoryId
    return $result
}

if (Get-Module -Name PSReadLine -ErrorAction SilentlyContinue) {
    $Global:__MinaState.HasPSReadLine = $true
    $Global:__MinaState.OriginalPSConsoleHostReadLine = $function:PSConsoleHostReadLine

    function Global:PSConsoleHostReadLine {
        $commandLine = $Global:__MinaState.OriginalPSConsoleHostReadLine.Invoke()
        $Global:__MinaState.IsInExecution = $true
        __Mina-Emit-OSC "133" @("C")
        return $commandLine
    }
}

$initialCwd = __Mina-Get-SafeCwd
if ($initialCwd) {
    __Mina-Emit-OSC "7" @("$(__Mina-Path-To-FileUri $initialCwd)")
}

$env:MINA_SHELL_INTEGRATION = "1"
