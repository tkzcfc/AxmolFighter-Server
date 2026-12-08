#!/usr/bin/env pwsh
$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "battle-common.ps1")

$init = Initialize-BattleServer -ServerRoot $PSScriptRoot
Set-Location $init.BattleDir

$config = if ($args.Count -gt 0) { $args[0] } else { "config/battle.toml" }
$extra = @($args | Select-Object -Skip 1)
$code = Invoke-BattleWatchLoop -Exe $init.Exe -Config $config -ExtraArgs $extra
exit $code
