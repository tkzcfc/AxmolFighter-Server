#!/usr/bin/env pwsh
# Shared local helpers for run-battle.ps1 / watch-battle.ps1.

function Initialize-BattleServer {
    param(
        [Parameter(Mandatory = $true)]
        [string]$ServerRoot
    )

    if ($PSVersionTable.PSVersion -ge [version]'7.4') {
        $PSNativeCommandUseErrorActionPreference = $false
    }

    $battleDir = Join-Path $ServerRoot "battle"
    $buildDir = Join-Path $battleDir "build"
    $binDir = Join-Path $battleDir "bin"

    Push-Location $battleDir
    try {
        if (-not (Test-Path -LiteralPath $buildDir)) {
            cmake -S . -B build
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }

        cmake --build build --config Release
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    finally {
        Pop-Location
    }

    $exeSuffix = if ($IsWindows -or $env:OS -eq "Windows_NT") { ".exe" } else { "" }
    $exe = @(
        "Release/battle_server$exeSuffix",
        "Debug/battle_server$exeSuffix",
        "battle_server$exeSuffix"
    ) | ForEach-Object { Join-Path $binDir $_ } |
        Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1

    if (-not $exe) {
        Write-Error "battle_server binary not found under $binDir"
        exit 1
    }

    [pscustomobject]@{
        BattleDir = $battleDir
        Exe       = $exe
    }
}

function Invoke-BattleProcess {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Exe,
        [Parameter(Mandatory = $true)]
        [string]$Config,
        [string[]]$ExtraArgs = @()
    )

    if ($PSVersionTable.PSVersion -ge [version]'7.4') {
        $PSNativeCommandUseErrorActionPreference = $false
    }

    if ($ExtraArgs -and $ExtraArgs.Count -gt 0) {
        & $Exe $Config @ExtraArgs
    }
    else {
        & $Exe $Config
    }

    if ($null -eq $LASTEXITCODE) {
        return 1
    }
    return $LASTEXITCODE
}

function Invoke-BattleWatchLoop {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Exe,
        [Parameter(Mandatory = $true)]
        [string]$Config,
        [string[]]$ExtraArgs = @(),
        [int]$RestartDelaySeconds = 2
    )

    Write-Host "Watching battle '$Exe' with config '$Config'; restarting nonzero exits after ${RestartDelaySeconds}s."
    while ($true) {
        Write-Host "Starting battle."
        $code = Invoke-BattleProcess -Exe $Exe -Config $Config -ExtraArgs $ExtraArgs
        if ($code -eq 0) {
            Write-Host "Battle exited 0 (normal stop); not restarting."
            return 0
        }
        Write-Host "Battle exited $code; restarting in ${RestartDelaySeconds}s."
        Start-Sleep -Seconds $RestartDelaySeconds
    }
}
