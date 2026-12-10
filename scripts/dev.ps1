#Requires -Version 5.1
<#
.SYNOPSIS
Build island, stop the previous development instance, copy the binary to a
separate runtime folder, restart it and verify which build is running.

.DESCRIPTION
Why a copy at all: `cargo build` rewrites target\release\island.exe while the
app is running, which the linker refuses (failed to remove ...). Running from a
folder of its own means the build and the running process never share a file,
and the running process can be restarted at any time.

Safety: the script stops only an instance whose executable path is exactly the
runtime copy. An island.exe running from anywhere else is reported and the
script stops, because the single-instance mutex would make the new copy exit
silently and the report would be a lie.

.PARAMETER RuntimeDir
Where the dev copy lives. Deliberately outside the repo: a running exe inside
target\ would be deleted by the next build.

.PARAMETER NoBuild
Restart the existing runtime copy without building.

.PARAMETER NoStart
Build and copy, but do not start anything.

.EXAMPLE
.\scripts\dev.ps1
.\scripts\dev.ps1 -NoBuild
.\scripts\dev.ps1 -NoStart
#>
[CmdletBinding()]
param(
    [string]$Configuration = 'release',
    [string]$RuntimeDir = (Join-Path $env:LOCALAPPDATA 'island-dev'),
    [switch]$NoBuild,
    [switch]$NoStart,
    [int]$TimeoutSec = 20
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Log([string]$Message) { Write-Host "[dev] $Message" }
function Fail([string]$Message) {
    Write-Host "[dev] ERROR $Message" -ForegroundColor Red
    exit 1
}

$repo = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path (Join-Path $repo 'Cargo.toml'))) { Fail "no Cargo.toml above $PSScriptRoot" }

$builtExe = Join-Path $repo "target\$Configuration\island.exe"
$runtimeExe = Join-Path $RuntimeDir 'island.exe'

# 1. Build.
if (-not $NoBuild) {
    Log "building ($Configuration)"
    Push-Location $repo
    # cargo narrates on stderr, and with $ErrorActionPreference = Stop that is a
    # terminating NativeCommandError even on a successful build.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & cargo build --release 2>&1 | ForEach-Object { Write-Host "    $_" }
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
        Pop-Location
    }
    if ($code -ne 0) { Fail "cargo build failed (exit $code)" }
}
if (-not (Test-Path $builtExe)) { Fail "no binary at $builtExe" }

$expected = (& $builtExe --build-id).Trim()
if (-not $expected) { Fail "$builtExe did not report a build id" }
Log "built  $expected"

# 2. Stop the previous dev instance - and only that one.
function Get-DevInstance {
    Get-Process -Name island -ErrorAction SilentlyContinue | Where-Object {
        $_.Path -and ([IO.Path]::GetFullPath($_.Path) -eq [IO.Path]::GetFullPath($runtimeExe))
    }
}
$foreign = @(Get-Process -Name island -ErrorAction SilentlyContinue | Where-Object {
    -not $_.Path -or ([IO.Path]::GetFullPath($_.Path) -ne [IO.Path]::GetFullPath($runtimeExe))
})
if ($foreign.Count -gt 0) {
    $list = ($foreign | ForEach-Object { "    pid $($_.Id)  $($_.Path)" }) -join [Environment]::NewLine
    Fail ("another island.exe is running from a different path. The single-instance mutex would make the dev copy exit immediately, so nothing was started." + [Environment]::NewLine + $list + [Environment]::NewLine + 'Stop it first; this script only stops the dev instance it owns.')
}

$running = @(Get-DevInstance)
foreach ($proc in $running) {
    Log "stopping pid $($proc.Id)"
    $proc | Stop-Process -Force
}
if ($running.Count -gt 0) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((@(Get-DevInstance).Count -gt 0) -and ((Get-Date) -lt $deadline)) { Start-Sleep -Milliseconds 100 }
    if (@(Get-DevInstance).Count -gt 0) { Fail 'the previous instance did not exit' }
}

# The exe stays locked until the process object is really gone, so wait for the
# file itself rather than for the process list to look empty.
$deadline = (Get-Date).AddSeconds($TimeoutSec)
while ($true) {
    try {
        $stream = [IO.File]::Open($runtimeExe, 'Open', 'ReadWrite', 'None')
        $stream.Close()
        break
    } catch [System.IO.FileNotFoundException] {
        break
    } catch [System.IO.IOException] {
        if ((Get-Date) -gt $deadline) { Fail "$runtimeExe is still locked by another process" }
        Start-Sleep -Milliseconds 100
    }
}

# 3. Copy the new build into the runtime folder.
New-Item -ItemType Directory -Force -Path $RuntimeDir | Out-Null
$attempt = 0
while ($true) {
    try { Copy-Item -Path $builtExe -Destination $runtimeExe -Force; break }
    catch {
        $attempt++
        if ($attempt -ge 20) { Fail "could not copy the binary: $($_.Exception.Message)" }
        Start-Sleep -Milliseconds 150
    }
}
$copied = (& $runtimeExe --build-id).Trim()
if ($copied -ne $expected) { Fail "the copy reports '$copied' but the build is '$expected'" }
Log "copied $copied -> $RuntimeDir"

$stateFile = Join-Path $RuntimeDir 'dev-state.json'
if ($NoStart) {
    # Nothing is running now, so a leftover state file would claim otherwise.
    Remove-Item -Path $stateFile -ErrorAction SilentlyContinue
    Log 'not starting (-NoStart)'
    exit 0
}

# 4. Start it.
$proc = Start-Process -FilePath $runtimeExe -WorkingDirectory $RuntimeDir -PassThru
Start-Sleep -Milliseconds 800
if ($proc.HasExited) { Fail "the instance exited immediately (code $($proc.ExitCode)); run $runtimeExe by hand to see why" }

# 5. Verify what is actually running, not what was asked for.
$live = Get-Process -Id $proc.Id -ErrorAction SilentlyContinue
if (-not $live) { Fail 'the started process is gone' }
if ([IO.Path]::GetFullPath($live.Path) -ne [IO.Path]::GetFullPath($runtimeExe)) {
    Fail "the running instance is $($live.Path), not the dev copy"
}
$verified = (& $runtimeExe --build-id).Trim()
if ($verified -ne $expected) { Fail "the running build is '$verified', expected '$expected'" }

$state = [ordered]@{
    build_id = $expected
    pid      = $proc.Id
    exe      = $runtimeExe
    started  = (Get-Date).ToString('o')
}
$state | ConvertTo-Json | Set-Content -Path $stateFile -Encoding UTF8

Log "running pid $($proc.Id) build $verified"
Log 'the island is hidden by default: hover the top-centre edge or press Ctrl+Alt+Space'
exit 0
