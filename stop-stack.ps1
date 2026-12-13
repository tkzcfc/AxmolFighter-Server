#!/usr/bin/env pwsh
$ErrorActionPreference = "Stop"

. (Join-Path $PSScriptRoot "run-stack-common.ps1")

$ctx = New-StackContext -ServerRoot $PSScriptRoot
$result = Stop-OwnedStack -Context $ctx
exit $result.ExitCode
