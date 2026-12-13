#!/usr/bin/env pwsh
$ErrorActionPreference = "Stop"

. (Join-Path $PSScriptRoot "run-stack-common.ps1")

$originalLocation = Get-Location
try {
    $ctx = New-StackContext -ServerRoot $PSScriptRoot
    Set-Location $ctx.GameDir

    Write-Host "Building gateway, game, town..."
    cargo build -p gateway -p game -p town
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    foreach ($exe in @($ctx.GatewayExe, $ctx.GameExe, $ctx.TownExe)) {
        if (-not (Test-Path -LiteralPath $exe)) {
            Write-Error "Built binary not found: $exe"
            exit 1
        }
    }

    Write-Host "Starting gateway, game, town (new windows)..."
    $result = Start-OwnedStack -Context $ctx -Windowed
    if ($result.Ok) {
        Write-Host "Stack started in 3 foreground windows. Native PIDs are in .run-stack.registry.json (not window wrappers)."
        Write-Host "Stop with: ./stop-stack.ps1"
        exit 0
    }
    Write-Error $result.Message
    exit $result.ExitCode
}
finally {
    Set-Location $originalLocation
}
