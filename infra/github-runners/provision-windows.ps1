<#
.SYNOPSIS
    Idempotent Windows x64 provisioner for Awaken self-hosted GitHub Actions runners.
.DESCRIPTION
    Hardens Git and Cargo settings, checks MSVC/Rust/Node/pnpm/gh/WSL2 prerequisites,
    renders %USERPROFILE%\.wslconfig from templates/wslconfig.tmpl, and optionally
    registers the AwakenStartV2rayN Scheduled Task for WSL2/Windows proxy automation.
#>
[CmdletBinding()]
param(
    [switch]$DryRun,
    [switch]$Check,
    [switch]$Register,
    [string]$RunnerDir = "C:\actions-runner",
    [string]$WorkFolder = "C:\actions-runner\_work",
    [string]$RunnerName = "win-x64-awaken-win",
    [int]$ProxyPort = 10808,
    [string]$V2rayNPath = "",
    [switch]$EnableProxyTask,
    [string]$WslDistro = "awaken-wsl-runner",
    [string]$WslNetworkingMode = "mirrored",
    [string]$WslMemory = "20GB",
    [string]$WslSwap = "12GB",
    [int]$WslProcessors = 8,
    [string]$PipIndexUrl = "https://pypi.tuna.tsinghua.edu.cn/simple",
    [string]$SccacheEndpoint = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$WslConfigTemplate = Join-Path $ScriptDir "templates\wslconfig.tmpl"
$DoctorScript = Join-Path $ScriptDir "runner_doctor.py"
$CanonicalLabels = "self-hosted,windows,x64,awaken-win,cap-win"
$RepositoryUrl = "https://github.com/awakenworks/awaken"

function Write-Info([string]$Message) {
    Write-Host "[provision-windows] $Message"
}

function Write-Warn([string]$Message) {
    Write-Warning "[provision-windows] $Message"
}

function Write-Utf8NoBomIfChanged([string]$Path, [string]$Content) {
    if ($DryRun) {
        Write-Info "[dry-run] would ensure file: $Path"
        return
    }
    $Parent = Split-Path -Parent $Path
    if ($Parent -and -not (Test-Path $Parent)) {
        New-Item -ItemType Directory -Path $Parent -Force | Out-Null
    }
    $Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    if (Test-Path $Path) {
        $Existing = [System.IO.File]::ReadAllText($Path, $Utf8NoBom)
        if ($Existing -eq $Content) {
            Write-Info "unchanged: $Path"
            return
        }
    }
    [System.IO.File]::WriteAllText($Path, $Content, $Utf8NoBom)
    Write-Info "updated: $Path"
}

function Set-GitHardening {
    $Settings = @(
        @("core.longpaths", "true"),
        @("core.autocrlf", "false"),
        @("http.version", "HTTP/1.1"),
        @("http.postBuffer", "524288000"),
        @("http.lowSpeedTime", "120")
    )
    foreach ($Pair in $Settings) {
        if ($DryRun) {
            Write-Info "[dry-run] would run: git config --global $($Pair[0]) $($Pair[1])"
        } else {
            & git config --global $Pair[0] $Pair[1]
        }
    }
    if ($EnableProxyTask -or -not [string]::IsNullOrWhiteSpace($V2rayNPath)) {
        $ProxyUrl = "http://127.0.0.1:$ProxyPort"
        if ($DryRun) {
            Write-Info "[dry-run] would run: git config --global http.https://github.com/.proxy $ProxyUrl"
        } else {
            & git config --global "http.https://github.com/.proxy" $ProxyUrl
        }
    }
    if (-not $DryRun) {
        Write-Info "configured global Git hardening (longpaths=true, autocrlf=false, HTTP/1.1)"
    }
}

function Test-Prerequisites {
    $Tools = @("git", "cargo", "rustup", "cargo-nextest", "node", "pnpm", "python", "gh", "sccache")
    $Missing = @()
    foreach ($Tool in $Tools) {
        if (-not (Get-Command $Tool -ErrorAction SilentlyContinue)) {
            $Missing += $Tool
        }
    }

    $VsWhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    $HasMsvc = $false
    if (Get-Command cl.exe -ErrorAction SilentlyContinue) {
        $HasMsvc = $true
    } elseif (Test-Path $VsWhere) {
        $VsPath = & $VsWhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if (-not [string]::IsNullOrWhiteSpace($VsPath)) {
            $HasMsvc = $true
        }
    }
    if (-not $HasMsvc) {
        $Missing += "MSVC Build Tools (cl.exe)"
    }

    if ($Missing.Count -gt 0) {
        Write-Warn "Missing Windows runner prerequisites: $($Missing -join ', ')"
    } else {
        Write-Info "verified MSVC, Rust, cargo-nextest, Node, pnpm, Python, Git, gh"
    }

    if (Get-Command wsl.exe -ErrorAction SilentlyContinue) {
        $Distros = (& wsl.exe -l -q 2>$null) -replace "`0", "" | ForEach-Object { $_.Trim() } | Where-Object { $_ }
        if ($Distros -contains $WslDistro) {
            Write-Info "verified WSL2 distro '$WslDistro' is registered"
        } else {
            Write-Warn "WSL2 distro '$WslDistro' not found in 'wsl -l -q' (present: $($Distros -join ', '))"
        }
    } else {
        Write-Warn "wsl.exe not found on PATH"
    }
}

function Install-CargoAndPipConfig {
    $CargoConfig = @"
# Managed by infra/github-runners/provision-windows.ps1 (profile: windows-x64)
[build]
incremental = false

[net]
retry = 5
git-fetch-with-cli = true

[http]
timeout = 120
"@ + "`n"
    Write-Utf8NoBomIfChanged (Join-Path $env:USERPROFILE ".cargo\config.toml") $CargoConfig

    $PipConfig = @"
# Managed by infra/github-runners/provision-windows.ps1 (profile: windows-x64)
[global]
index-url = $PipIndexUrl
timeout = 60
retries = 5
"@ + "`n"
    Write-Utf8NoBomIfChanged (Join-Path $env:USERPROFILE "pip\pip.ini") $PipConfig

    $EnvLines = @(
        "SCCACHE_CACHE_SIZE=20G",
        "NEXTEST_TEST_THREADS=4",
        "AWAKEN_SCCACHE_ENDPOINT=$SccacheEndpoint"
    )
    if (-not [string]::IsNullOrWhiteSpace($SccacheEndpoint)) {
        $EnvLines += "SCCACHE_ENDPOINT=$SccacheEndpoint"
    }
    Write-Utf8NoBomIfChanged (Join-Path $RunnerDir ".env") (($EnvLines -join "`n") + "`n")
}

function Install-WslConfig {
    if (-not (Test-Path $WslConfigTemplate)) {
        throw "Template not found: $WslConfigTemplate"
    }
    $Rendered = Get-Content -Path $WslConfigTemplate -Raw -Encoding UTF8
    $Rendered = $Rendered.Replace("{{NETWORKING_MODE}}", $WslNetworkingMode)
    $Rendered = $Rendered.Replace("{{MEMORY}}", $WslMemory)
    $Rendered = $Rendered.Replace("{{SWAP}}", $WslSwap)
    $Rendered = $Rendered.Replace("{{PROCESSORS}}", "$WslProcessors")
    $Target = Join-Path $env:USERPROFILE ".wslconfig"
    Write-Utf8NoBomIfChanged $Target $Rendered
}

function Ensure-V2rayNTask {
    if (-not $EnableProxyTask -and [string]::IsNullOrWhiteSpace($V2rayNPath)) {
        Write-Info "proxy Scheduled Task not requested (pass -EnableProxyTask -V2rayNPath <exe> to configure AwakenStartV2rayN)"
        return
    }
    $TaskName = "AwakenStartV2rayN"
    $ExePath = $V2rayNPath
    if ([string]::IsNullOrWhiteSpace($ExePath)) {
        $ExePath = "C:\tools\v2rayN\v2rayN.exe"
    }
    if ($DryRun) {
        Write-Info "[dry-run] would create/update Scheduled Task '$TaskName' (RunLevel=Highest, LogonType=Interactive, Trigger=AtLogOn, Execute='$ExePath', ProxyPort=$ProxyPort)"
        return
    }
    if (-not (Test-Path $ExePath)) {
        throw "v2rayN executable not found at '$ExePath'; pass -V2rayNPath with the exact path."
    }
    $Action = New-ScheduledTaskAction -Execute $ExePath -WorkingDirectory (Split-Path -Parent $ExePath)
    $Trigger = New-ScheduledTaskTrigger -AtLogOn
    $Principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Highest
    $Settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
    Register-ScheduledTask -TaskName $TaskName -Action $Action -Trigger $Trigger -Principal $Principal -Settings $Settings -Force | Out-Null
    Write-Info "configured Scheduled Task '$TaskName' -> $ExePath (RunLevel=Highest, LogonType=Interactive, AtLogOn)"
}

function Invoke-RunnerRegistration {
    if (-not $Register) {
        return
    }
    if ($DryRun) {
        Write-Info "[dry-run] would run $RunnerDir\config.cmd --unattended --url $RepositoryUrl --name $RunnerName --labels $CanonicalLabels --work $WorkFolder using GITHUB_RUNNER_TOKEN env var"
        return
    }
    if ([string]::IsNullOrWhiteSpace($env:GITHUB_RUNNER_TOKEN)) {
        throw "-Register requires GITHUB_RUNNER_TOKEN in the environment (never logged or saved)."
    }
    $ConfigCmd = Join-Path $RunnerDir "config.cmd"
    if (-not (Test-Path $ConfigCmd)) {
        throw "Runner config.cmd not found at '$ConfigCmd'"
    }
    Push-Location $RunnerDir
    try {
        & $ConfigCmd --unattended --replace --url $RepositoryUrl --token $env:GITHUB_RUNNER_TOKEN --name $RunnerName --labels $CanonicalLabels --work $WorkFolder
    } finally {
        Remove-Item Env:GITHUB_RUNNER_TOKEN -ErrorAction SilentlyContinue
        Pop-Location
    }
    Write-Info "registered Windows runner with labels: $CanonicalLabels"
}

Write-Info "profile=windows-x64 runner_dir=$RunnerDir work_folder=$WorkFolder wsl_distro=$WslDistro dry_run=$DryRun"
if (-not $DryRun) {
    New-Item -ItemType Directory -Path $RunnerDir -Force | Out-Null
    New-Item -ItemType Directory -Path $WorkFolder -Force | Out-Null
} else {
    Write-Info "[dry-run] would ensure directories: $RunnerDir, $WorkFolder"
}

Set-GitHardening
Test-Prerequisites
Install-CargoAndPipConfig
Install-WslConfig
Ensure-V2rayNTask
Invoke-RunnerRegistration

if ($Check) {
    Write-Info "running runner_doctor.py verification..."
    & python $DoctorScript --profile windows-x64 --runner-dir $RunnerDir --work-folder $WorkFolder
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }
}
