<#
.SYNOPSIS
    Installs (or removes) the daily Windows Task Scheduler maintenance job for
    Awaken's Windows x64 self-hosted GitHub Actions runner.
.DESCRIPTION
    Schedules `infra/github-runners/runner_health.py --apply` daily using
    profile settings from `infra/github-runners/manifest.toml`. Safe reclaim
    primitives only prune stale runner artifacts under `<RunnerRoot>\_diag` and
    `<RunnerRoot>\_work`, never following symlinks or touching active (<1h) files.
#>
[CmdletBinding()]
param(
    [string]$TaskName = "AwakenRunnerHealth",
    [string]$Profile = "windows-x64",
    [string]$RunnerRoot = "C:\actions-runner",
    [string]$RepoRoot = "C:\actions-runner\_work\awaken\awaken",
    [string]$PythonExe = "python",
    [string]$RunAt = "03:15",
    [Nullable[double]]$MinFreeGb = $null,
    [Nullable[double]]$WarnFreeGb = $null,
    [switch]$DryRun,
    [switch]$Uninstall
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Write-Info([string]$Message) {
    Write-Host "[install-runner-health-task] $Message"
}

if ($Uninstall) {
    if ($DryRun) {
        Write-Info "[dry-run] would unregister Scheduled Task '$TaskName'"
        exit 0
    }
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
    Write-Info "removed Scheduled Task '$TaskName' (if present)"
    exit 0
}

$HealthScript = Join-Path $RepoRoot "infra\github-runners\runner_health.py"
$ArgList = @(
    "`"$HealthScript`"",
    "--apply",
    "--profile", $Profile,
    "--runner-root", "`"$RunnerRoot`"",
    "--path", "`"$RunnerRoot`""
)
if ($null -ne $MinFreeGb) {
    $ArgList += @("--min-free-gb", "$MinFreeGb")
}
if ($null -ne $WarnFreeGb) {
    $ArgList += @("--warn-free-gb", "$WarnFreeGb")
}
$Arguments = $ArgList -join " "

# Canonical invocation preview (explicitly invokes runner_health.py --apply)
$InvocationPreview = "$PythonExe `"$RepoRoot\infra\github-runners\runner_health.py`" --apply --profile $Profile --runner-root `"$RunnerRoot`" --path `"$RunnerRoot`""
if ($DryRun) {
    Write-Info "[dry-run] would register daily Scheduled Task '$TaskName' at $RunAt"
    Write-Info "[dry-run] command: $InvocationPreview"
    Write-Info "[dry-run] args   : $Arguments"
    exit 0
}

if (-not (Test-Path $HealthScript)) {
    throw "Health script not found at '$HealthScript'; pass -RepoRoot pointing to the Awaken checkout."
}

$Action = New-ScheduledTaskAction -Execute $PythonExe -Argument $Arguments -WorkingDirectory $RunnerRoot
$Trigger = New-ScheduledTaskTrigger -Daily -At $RunAt
$Principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType S4U -RunLevel Limited
$Settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -StartWhenAvailable `
    -ExecutionTimeLimit (New-TimeSpan -Minutes 30)

Register-ScheduledTask `
    -TaskName $TaskName `
    -Action $Action `
    -Trigger $Trigger `
    -Principal $Principal `
    -Settings $Settings `
    -Description "Daily health check and safe auto-reclaim for Awaken GitHub Actions runner ($Profile)" `
    -Force | Out-Null

Write-Info "installed daily Scheduled Task '$TaskName' at $RunAt -> $PythonExe $Arguments"
