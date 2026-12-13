#!/usr/bin/env pwsh
# Stack ownership helper for start-stack / start-stack-bg / stop-stack.
# Dot-sourcing this file does not build, spawn, or stop anything.
# Window workers call Start-StackServiceForRun; the parent never registers a wrapper PID.

$script:AxmolStackRuntimeOverride = $null
$script:AxmolStackHelperPath = [string]$MyInvocation.MyCommand.Path

function Set-StackRuntime {
    param($Runtime)
    $script:AxmolStackRuntimeOverride = $Runtime
}

function Get-StackRuntime {
    if ($null -ne $script:AxmolStackRuntimeOverride) {
        return $script:AxmolStackRuntimeOverride
    }
    if ($env:AXMOL_STACK_TEST_RUNTIME -eq '1') {
        throw 'AXMOL_STACK_TEST_RUNTIME=1 blocks the default process runtime. Tests must call Set-StackRuntime with a fake.'
    }
    return New-DefaultStackRuntime
}

function Get-StackHelperPath {
    if (-not [string]::IsNullOrWhiteSpace($script:AxmolStackHelperPath)) {
        return [string]$script:AxmolStackHelperPath
    }
    return [string]$MyInvocation.MyCommand.Path
}

function Get-StackPwshExePath {
    $name = 'pwsh'
    if (Test-StackIsWindows) { $name = 'pwsh.exe' }
    $fallback = Join-Path $PSHOME $name
    try {
        $proc = Get-Process -Id $PID -ErrorAction Stop
        if (-not [string]::IsNullOrWhiteSpace([string]$proc.Path)) {
            return [string]$proc.Path
        }
    } catch {
    }
    return $fallback
}

function Test-StackIsWindows {
    return (($IsWindows -eq $true) -or ($env:OS -eq 'Windows_NT'))
}

function Test-StackIsMacOS {
    return ($IsMacOS -eq $true)
}

function Get-StackExeSuffix {
    if (Test-StackIsWindows) { return '.exe' }
    return ''
}

function Test-StackExePathEqual {
    param([string]$A, [string]$B)
    if (Test-StackIsWindows) {
        return [string]::Equals([string]$A, [string]$B, [System.StringComparison]::OrdinalIgnoreCase)
    }
    return [string]::Equals([string]$A, [string]$B, [System.StringComparison]::Ordinal)
}

function Get-StackExpectedExePath {
    param($Context, [string]$ServiceName)
    switch ([string]$ServiceName) {
        'gateway' { return [string]$Context.GatewayExe }
        'game' { return [string]$Context.GameExe }
        'town' { return [string]$Context.TownExe }
    }
    return $null
}

function Get-StackServiceSpec {
    param($Context, [string]$ServiceName)
    foreach ($s in @($Context.Services)) {
        if ([string]$s.Name -eq [string]$ServiceName) { return $s }
    }
    return $null
}

function Get-StackServiceName {
    param($Item)
    if ($null -eq $Item) { return '' }
    $props = $Item.PSObject.Properties
    if ($null -ne $props['service']) { return [string]$Item.service }
    if ($null -ne $props['Service']) { return [string]$Item.Service }
    return ''
}

function Get-StackIdentityKey {
    param($Item, [int64]$Generation)
    $name = Get-StackServiceName $Item
    $childPid = 0
    $exe = ''
    $ticks = ''
    if ($null -eq $Item) {
        return ('{0}|{1}|{2}|{3}|{4}' -f [int64]$Generation, $name, $childPid, $exe, $ticks)
    }
    $props = $Item.PSObject.Properties
    if ($null -ne $props['pid']) { $childPid = [int]$Item.pid }
    elseif ($null -ne $props['Pid']) { $childPid = [int]$Item.Pid }
    if ($null -ne $props['exePath']) { $exe = [string]$Item.exePath }
    elseif ($null -ne $props['ExePath']) { $exe = [string]$Item.ExePath }
    if ($null -ne $props['startTicks']) { $ticks = [string]$Item.startTicks }
    elseif ($null -ne $props['StartTicks']) { $ticks = [string]$Item.StartTicks }
    return ('{0}|{1}|{2}|{3}|{4}' -f [int64]$Generation, $name, $childPid, $exe, $ticks)
}

function Get-StackItemsInStopOrder {
    param($Items)
    # Object[] buckets: @() on List[T] throws MethodException "Argument types do not match".
    $town = @()
    $game = @()
    $gateway = @()
    $other = @()
    if ($null -ne $Items) {
        foreach ($item in $Items) {
            if ($null -eq $item) { continue }
            $n = Get-StackServiceName $item
            switch ($n) {
                'town' { $town += ,$item }
                'game' { $game += ,$item }
                'gateway' { $gateway += ,$item }
                default { $other += ,$item }
            }
        }
    }
    return @($town + $game + $gateway + $other)
}

function ConvertTo-StackUtf8Base64 {
    param([string]$Text)
    return [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes([string]$Text))
}

function ConvertFrom-StackUtf8Base64 {
    param([string]$Base64)
    return [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([string]$Base64))
}

function Test-StackBase64Token {
    param([string]$Text)
    return ($Text -match '^[A-Za-z0-9+/]*={0,2}$')
}

function ConvertTo-StackPowerShellEncodedCommand {
    param([string]$Script)
    $bytes = [System.Text.Encoding]::Unicode.GetBytes([string]$Script)
    return [Convert]::ToBase64String($bytes)
}

function ConvertFrom-StackPowerShellEncodedCommand {
    param([string]$Encoded)
    $bytes = [Convert]::FromBase64String([string]$Encoded)
    return [System.Text.Encoding]::Unicode.GetString($bytes)
}

function New-StackWindowWorkerPayload {
    param(
        [string]$HelperPath,
        [string]$ServerRoot,
        [string]$RunId,
        [int64]$Generation,
        [string]$ServiceName
    )
    $obj = [pscustomobject]@{
        helper     = [string]$HelperPath
        root       = [string]$ServerRoot
        runId      = [string]$RunId
        generation = [int64]$Generation
        service    = [string]$ServiceName
    }
    $json = ConvertTo-Json -InputObject $obj -Depth 4 -Compress
    return ConvertTo-StackUtf8Base64 $json
}

function ConvertFrom-StackWindowWorkerPayload {
    param([string]$PayloadBase64)
    if (-not (Test-StackBase64Token $PayloadBase64)) {
        throw 'Window payload is not base64.'
    }
    $json = ConvertFrom-StackUtf8Base64 $PayloadBase64
    $obj = $json | ConvertFrom-Json
    return [pscustomobject]@{
        HelperPath = [string]$obj.helper
        ServerRoot = [string]$obj.root
        RunId      = [string]$obj.runId
        Generation = [int64]$obj.generation
        ServiceName = [string]$obj.service
    }
}

function New-StackWindowWorkerScript {
    param([string]$PayloadBase64)
    if (-not (Test-StackBase64Token $PayloadBase64)) {
        throw 'Window worker payload is not base64.'
    }
    $script = @'
$ErrorActionPreference = 'Stop'
$json = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('@@PAYLOAD@@'))
$cfg = $json | ConvertFrom-Json
. ([string]$cfg.helper)
$ctx = New-StackContext -ServerRoot ([string]$cfg.root)
try { $Host.UI.RawUI.WindowTitle = [string]$cfg.service } catch {}
$one = Start-StackServiceForRun -Context $ctx -RunId ([string]$cfg.runId) -Generation ([int64]$cfg.generation) -ServiceName ([string]$cfg.service)
if (-not $one.Ok) {
    Write-Host ([string]$one.Message)
    Write-Host 'Start failed. Close this window or press Enter.' -ForegroundColor Yellow
    Read-Host
    exit 1
}
# The window follows the registered child for its entire lifetime. Only cleanup has a timeout.
$one.Held.Process.WaitForExit()
Write-Host ''
Write-Host 'Process exited. Close this window or press Enter.' -ForegroundColor Yellow
Read-Host
'@
    return $script.Replace('@@PAYLOAD@@', $PayloadBase64)
}

function New-StackWindowWorkerCommand {
    param(
        [string]$HelperPath,
        [string]$ServerRoot,
        [string]$RunId,
        [int64]$Generation,
        [string]$ServiceName,
        [string]$PwshPath
    )
    if ([string]::IsNullOrWhiteSpace($PwshPath)) {
        $PwshPath = Get-StackPwshExePath
    }
    $payload = New-StackWindowWorkerPayload -HelperPath $HelperPath -ServerRoot $ServerRoot -RunId $RunId -Generation $Generation -ServiceName $ServiceName
    $worker = New-StackWindowWorkerScript -PayloadBase64 $payload
    $encoded = ConvertTo-StackPowerShellEncodedCommand $worker
    return [pscustomobject]@{
        PayloadBase64  = $payload
        WorkerScript   = $worker
        EncodedCommand = $encoded
        FilePath       = [string]$PwshPath
        ArgumentList   = @('-NoExit', '-NoProfile', '-EncodedCommand', $encoded)
    }
}

function New-StackMacWindowCommand {
    param(
        [string]$HelperPath,
        [string]$ServerRoot,
        [string]$RunId,
        [int64]$Generation,
        [string]$ServiceName,
        [string]$PwshPath
    )
    $win = New-StackWindowWorkerCommand -HelperPath $HelperPath -ServerRoot $ServerRoot -RunId $RunId -Generation $Generation -ServiceName $ServiceName -PwshPath $PwshPath
    $pwshB = ConvertTo-StackUtf8Base64 $win.FilePath
    $encB = ConvertTo-StackUtf8Base64 $win.EncodedCommand
    $lines = New-Object System.Collections.Generic.List[string]
    [void]$lines.Add('set -e')
    [void]$lines.Add("pwsh=`$(printf '%s' '$pwshB' | /usr/bin/base64 -D)")
    [void]$lines.Add("enc=`$(printf '%s' '$encB' | /usr/bin/base64 -D)")
    [void]$lines.Add('exec "$pwsh" -NoExit -NoProfile -EncodedCommand "$enc"')
    $bash = ($lines -join "`n")
    $innerB64 = ConvertTo-StackUtf8Base64 $bash
    if (-not (Test-StackBase64Token $innerB64)) {
        throw 'macOS worker payload is not base64.'
    }
    $cmd = "printf %s $innerB64 | /usr/bin/base64 -D | /bin/bash"
    return [pscustomobject]@{
        BashWorker     = $bash
        InnerBase64    = $innerB64
        Command        = $cmd
        Osascript      = "tell application `"Terminal`" to do script `"$cmd`""
        FilePath       = $win.FilePath
        EncodedCommand = $win.EncodedCommand
        PayloadBase64  = $win.PayloadBase64
    }
}

function Read-StackIdentityFromProcess {
    param($Process)
    if ($null -eq $Process) {
        return [pscustomobject]@{ Kind = 'Unreadable' }
    }
    try {
        if ($null -ne $Process.PSObject.Methods['Refresh']) {
            [void]$Process.Refresh()
        }
    } catch {
    }
    try {
        $hasExited = [bool]$Process.HasExited
    } catch {
        return [pscustomobject]@{ Kind = 'Unreadable' }
    }
    $childPid = 0
    try { $childPid = [int]$Process.Id } catch {
        return [pscustomobject]@{ Kind = 'Unreadable' }
    }
    if ($hasExited) {
        return [pscustomobject]@{ Kind = 'Exited'; Pid = $childPid }
    }
    try {
        $path = [string]$Process.Path
        $start = $Process.StartTime
        $ticks = [int64]$start.ToUniversalTime().Ticks
    } catch {
        return [pscustomobject]@{ Kind = 'Unreadable'; Pid = $childPid }
    }
    if ([string]::IsNullOrWhiteSpace($path)) {
        return [pscustomobject]@{ Kind = 'Unreadable'; Pid = $childPid }
    }
    return [pscustomobject]@{
        Kind       = 'Live'
        Pid        = $childPid
        ExePath    = $path
        StartTicks = $ticks
    }
}

function Test-StackProcessNotFound {
    param($ErrorRecord)
    if ($null -eq $ErrorRecord) { return $false }
    $ex = $ErrorRecord.Exception
    while ($null -ne $ex) {
        if ($ex -is [System.Management.Automation.ItemNotFoundException]) { return $true }
        $ex = $ex.InnerException
    }
    $id = [string]$ErrorRecord.FullyQualifiedErrorId
    if ($id -match 'NoProcessFoundForGivenId') { return $true }
    if ([string]$ErrorRecord.Exception.Message -match 'Cannot find a process') { return $true }
    return $false
}

function New-StackContext {
    param(
        [Parameter(Mandatory = $true)]
        [string]$ServerRoot,
        $Runtime
    )
    if ($null -eq $Runtime) { $Runtime = Get-StackRuntime }
    $root = [System.IO.Path]::GetFullPath($ServerRoot)
    $gameDir = Join-Path $root 'game'
    $binDir = Join-Path (Join-Path $gameDir 'target') 'debug'
    $suffix = Get-StackExeSuffix
    $gatewayExe = Join-Path $binDir ("gateway$suffix")
    $gameExe = Join-Path $binDir ("game$suffix")
    $townExe = Join-Path $binDir ("town$suffix")
    $services = @(
        [pscustomobject]@{ Name = 'gateway'; ExePath = $gatewayExe; Args = @('gateway/gateway.toml'); DelaySeconds = 2 }
        [pscustomobject]@{ Name = 'game'; ExePath = $gameExe; Args = @('game/game.toml'); DelaySeconds = 1 }
        [pscustomobject]@{ Name = 'town'; ExePath = $townExe; Args = @('town/town.toml'); DelaySeconds = 0 }
    )
    return [pscustomobject]@{
        ServerRoot      = $root
        GameDir         = $gameDir
        BinDir          = $binDir
        ExeSuffix       = $suffix
        GatewayExe      = $gatewayExe
        GameExe         = $gameExe
        TownExe         = $townExe
        Services        = $services
        RegistryPath    = Join-Path $root '.run-stack.registry.json'
        LockPath        = Join-Path $root '.run-stack.lock'
        LegacyPidPath   = Join-Path $root '.run-stack.pids'
        HelperPath      = Get-StackHelperPath
        Runtime         = $Runtime
        RegistryWaitTimeoutSeconds = 30
        WaitExitTimeoutMs = 5000
    }
}

function New-DefaultStackRuntime {
    return [pscustomobject]@{
        GetProcessById = {
            param($Id)
            Get-Process -Id $Id -ErrorAction Stop
        }
        StopProcessObject = {
            param($Process)
            Stop-Process -InputObject $Process -Force -ErrorAction Stop
        }
        WaitProcessObject = {
            param($Process, $TimeoutMs)
            if ($null -eq $Process) { return }
            if ($null -eq $TimeoutMs -or [int]$TimeoutMs -le 0) { $TimeoutMs = 5000 }
            try {
                if ($null -ne $Process.PSObject.Methods['WaitForExit']) {
                    [void]$Process.WaitForExit([int]$TimeoutMs)
                    return
                }
            } catch {
            }
            $sec = [Math]::Max(1, [int][Math]::Ceiling([double]$TimeoutMs / 1000.0))
            Wait-Process -Id $Process.Id -Timeout $sec -ErrorAction SilentlyContinue
        }
        StartNative = {
            param($FilePath, $ArgumentList, $WorkingDirectory)
            $args = @($ArgumentList)
            if ($args.Count -gt 0) {
                return Start-Process -FilePath $FilePath -ArgumentList $args -WorkingDirectory $WorkingDirectory -PassThru
            }
            return Start-Process -FilePath $FilePath -WorkingDirectory $WorkingDirectory -PassThru
        }
        FindByPath = {
            param($ExePath)
            $found = @()
            $procs = Get-Process -ErrorAction SilentlyContinue
            foreach ($p in @($procs)) {
                $ident = Read-StackIdentityFromProcess $p
                if ($ident.Kind -ne 'Live') { continue }
                if (Test-StackExePathEqual $ident.ExePath $ExePath) {
                    $found += $p
                }
            }
            return @($found)
        }
        OpenExclusive = {
            param($Path)
            return [System.IO.File]::Open(
                [string]$Path,
                [System.IO.FileMode]::OpenOrCreate,
                [System.IO.FileAccess]::ReadWrite,
                [System.IO.FileShare]::None
            )
        }
        SleepSeconds = {
            param($Seconds)
            if ([double]$Seconds -gt 0) { Start-Sleep -Seconds ([double]$Seconds) }
        }
        UtcNow = { [datetime]::UtcNow }
        TestPath = { param($Path) Test-Path -LiteralPath $Path }
        ReadText = { param($Path) [System.IO.File]::ReadAllText($Path) }
        WriteText = {
            param($Path, $Text)
            $dir = Split-Path -Parent $Path
            if ($dir -and -not (Test-Path -LiteralPath $dir)) {
                New-Item -ItemType Directory -Force -Path $dir | Out-Null
            }
            [System.IO.File]::WriteAllText($Path, $Text)
        }
        MoveFile = {
            param($From, $To)
            # Same-directory overwrite rename. Not crash-atomic.
            [IO.File]::Move([string]$From, [string]$To, $true)
        }
        RemoveFile = {
            param($Path)
            if (Test-Path -LiteralPath $Path) {
                Remove-Item -LiteralPath $Path -Force
            }
        }
        StartWindowWorker = {
            param($Request)
            $pwsh = Get-StackPwshExePath
            if (Test-StackIsMacOS) {
                $mac = New-StackMacWindowCommand -HelperPath $Request.HelperPath -ServerRoot $Request.ServerRoot -RunId $Request.RunId -Generation ([int64]$Request.Generation) -ServiceName $Request.ServiceName -PwshPath $pwsh
                & osascript -e $mac.Osascript -e 'tell application "Terminal" to activate' | Out-Null
                return [pscustomobject]@{ WrapperId = $null }
            }
            $win = New-StackWindowWorkerCommand -HelperPath $Request.HelperPath -ServerRoot $Request.ServerRoot -RunId $Request.RunId -Generation ([int64]$Request.Generation) -ServiceName $Request.ServiceName -PwshPath $pwsh
            $wrapper = Start-Process -FilePath $win.FilePath -ArgumentList $win.ArgumentList -PassThru
            return [pscustomobject]@{ WrapperId = $wrapper.Id; Wrapper = $wrapper }
        }
        AfterCheck = $null
        LockWaiters = $null
        Events = $null
    }
}

function Add-StackRuntimeEvent {
    param($Runtime, [string]$Name)
    if ($null -eq $Runtime) { return }
    if ($null -eq $Runtime.Events) { return }
    $lockHeld = $false
    if ($null -ne $Runtime.PSObject.Properties['LockHeld']) {
        $lockHeld = [bool]$Runtime.LockHeld
    }
    [void]$Runtime.Events.Add("$Name lockHeld=$lockHeld")
}

function Enter-StackLock {
    param($Context, [int]$TimeoutMs = 30000)
    $deadline = ([datetime](& $Context.Runtime.UtcNow)).AddMilliseconds($TimeoutMs)
    while ($true) {
        try {
            $handle = & $Context.Runtime.OpenExclusive $Context.LockPath
            if ($null -ne $Context.Runtime.PSObject.Properties['LockHeld']) {
                $Context.Runtime.LockHeld = $true
            }
            Add-StackRuntimeEvent $Context.Runtime 'lock-enter'
            return $handle
        } catch {
            $now = [datetime](& $Context.Runtime.UtcNow)
            if ($now -ge $deadline) {
                throw "Timed out waiting for stack lock: $($_.Exception.Message)"
            }
            & $Context.Runtime.SleepSeconds 0.05
        }
    }
}

function Exit-StackLock {
    param($Context, $Handle)
    Add-StackRuntimeEvent $Context.Runtime 'lock-exit'
    $waiters = @()
    $rt = $Context.Runtime
    if ($null -ne $rt.PSObject.Properties['LockWaiters'] -and $null -ne $rt.LockWaiters) {
        # Index-copy: @() on List[scriptblock] throws MethodException "Argument types do not match".
        $n = 0
        if ($null -ne $rt.LockWaiters.PSObject.Properties['Count']) {
            $n = [int]$rt.LockWaiters.Count
        }
        for ($i = 0; $i -lt $n; $i++) {
            $waiters += ,($rt.LockWaiters[$i])
        }
        if ($null -ne $rt.LockWaiters.PSObject.Methods['Clear']) {
            $rt.LockWaiters.Clear()
        }
    }
    if ($null -ne $rt.PSObject.Properties['LockHeld']) {
        $rt.LockHeld = $false
    }
    if ($null -ne $Handle) {
        try {
            if ($null -ne $Handle.PSObject.Methods['Dispose']) {
                $Handle.Dispose()
            } elseif ($null -ne $Handle.PSObject.Methods['Close']) {
                $Handle.Close()
            }
        } catch {
        }
    }
    foreach ($w in $waiters) {
        try {
            & $w
        } catch {
            Add-StackRuntimeEvent $rt 'lock-waiter-failed'
        }
    }
}

function ConvertTo-StackRegistryJson {
    param($Record)
    $services = @()
    foreach ($svc in @($Record.services)) {
        $services += [pscustomobject]@{
            service    = [string]$svc.service
            pid        = [int]$svc.pid
            exePath    = [string]$svc.exePath
            startTicks = [string]$svc.startTicks
        }
    }
    $wire = [pscustomobject]@{
        schemaVersion = 1
        runId         = [string]$Record.runId
        generation    = [int64]$Record.generation
        state         = [string]$Record.state
        services      = $services
    }
    return ConvertTo-Json -InputObject $wire -Depth 8
}

function ConvertTo-StackInt64Ticks {
    param($Value)
    if ($null -eq $Value) { throw 'startTicks is missing' }
    if ($Value -is [double] -or $Value -is [float] -or $Value -is [decimal]) {
        throw 'startTicks must be a decimal string'
    }
    if ($Value -is [string]) { return [int64]$Value }
    if ($Value -is [int64] -or $Value -is [int32] -or $Value -is [int16] -or $Value -is [long]) {
        return [int64]$Value
    }
    throw 'startTicks must be a decimal string'
}

function Test-StackRegistryShape {
    param($Obj)
    if ($null -eq $Obj) { return 'registry json is empty' }
    try {
        $schema = [int]$Obj.schemaVersion
    } catch {
        return 'schemaVersion is missing or not an integer'
    }
    if ($schema -ne 1) { return "unsupported schemaVersion $schema" }
    $runId = [string]$Obj.runId
    if ([string]::IsNullOrWhiteSpace($runId)) { return 'runId is missing' }
    try {
        $generation = [int64]$Obj.generation
    } catch {
        return 'generation is missing or not an integer'
    }
    if ($generation -lt 1) { return 'generation must be >= 1' }
    $state = [string]$Obj.state
    if ($state -ne 'starting' -and $state -ne 'running' -and $state -ne 'cancelled') {
        return "unsupported state '$state'"
    }
    $services = @()
    if ($null -ne $Obj.services) { $services = @($Obj.services) }
    $seen = @{}
    foreach ($svc in $services) {
        $name = [string]$svc.service
        if ([string]::IsNullOrWhiteSpace($name)) { return 'service name is missing' }
        if ($name -ne 'gateway' -and $name -ne 'game' -and $name -ne 'town') {
            return 'service name must be gateway, game, or town'
        }
        if ($seen.ContainsKey($name)) { return ("duplicate service '{0}'" -f $name) }
        $seen[$name] = $true
        try {
            $childPid = [int]$svc.pid
        } catch {
            return 'service pid is missing or not an integer'
        }
        if ($childPid -le 0) { return 'service pid must be positive' }
        if ([string]::IsNullOrWhiteSpace([string]$svc.exePath)) { return 'service exePath is missing' }
        try {
            [void](ConvertTo-StackInt64Ticks $svc.startTicks)
        } catch {
            return $_.Exception.Message
        }
    }
    return $null
}

function ConvertTo-StackRegistryRecord {
    param($Obj)
    $services = @()
    if ($null -ne $Obj.services) {
        foreach ($svc in @($Obj.services)) {
            $services += [pscustomobject]@{
                service    = [string]$svc.service
                pid        = [int]$svc.pid
                exePath    = [string]$svc.exePath
                startTicks = [string](ConvertTo-StackInt64Ticks $svc.startTicks)
            }
        }
    }
    return [pscustomobject]@{
        schemaVersion = 1
        runId         = [string]$Obj.runId
        generation    = [int64]$Obj.generation
        state         = [string]$Obj.state
        services      = $services
    }
}

function Parse-StackRegistryText {
    param([string]$Text)
    $trim = ([string]$Text).Trim()
    if ($trim -eq '') {
        return [pscustomobject]@{ Kind = 'Malformed'; Error = 'registry is empty' }
    }
    $lines = @($trim -split '\r?\n' | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne '' })
    $allNumeric = $true
    foreach ($ln in $lines) {
        if ($ln -notmatch '^\d+$') { $allNumeric = $false; break }
    }
    if ($allNumeric -and $lines.Count -ge 1 -and $trim -notmatch 'schemaVersion') {
        return [pscustomobject]@{ Kind = 'Legacy'; Error = 'legacy numeric PID list' }
    }
    try {
        $obj = $trim | ConvertFrom-Json
    } catch {
        return [pscustomobject]@{ Kind = 'Malformed'; Error = 'registry is not json' }
    }
    $shape = Test-StackRegistryShape $obj
    if ($null -ne $shape) {
        return [pscustomobject]@{ Kind = 'Malformed'; Error = $shape }
    }
    return [pscustomobject]@{ Kind = 'Ok'; Record = (ConvertTo-StackRegistryRecord $obj) }
}

function Read-StackRegistry {
    param($Context)
    $rt = $Context.Runtime
    if (& $rt.TestPath $Context.RegistryPath) {
        $text = & $rt.ReadText $Context.RegistryPath
        return Parse-StackRegistryText $text
    }
    if (& $rt.TestPath $Context.LegacyPidPath) {
        return [pscustomobject]@{ Kind = 'Legacy'; Error = 'legacy numeric PID file .run-stack.pids' }
    }
    return [pscustomobject]@{ Kind = 'Missing' }
}

function Write-StackRegistry {
    param($Context, $Record)
    $json = ConvertTo-StackRegistryJson $Record
    $tmp = $Context.RegistryPath + '.tmp'
    & $Context.Runtime.WriteText $tmp $json
    & $Context.Runtime.MoveFile $tmp $Context.RegistryPath
}

function Remove-StackRegistryFile {
    param($Context)
    & $Context.Runtime.RemoveFile $Context.RegistryPath
}

function Test-StackRunStarting {
    param($Context, [string]$RunId, [int64]$Generation, $Record)
    if ($null -eq $Record) { return $false }
    if ([string]$Record.runId -ne [string]$RunId) { return $false }
    if ([int64]$Record.generation -ne [int64]$Generation) { return $false }
    if ([string]$Record.state -ne 'starting') { return $false }
    return $true
}

function New-StackResult {
    param(
        [bool]$Ok,
        [int]$ExitCode,
        [string]$Message,
        [int]$StoppedCount = 0,
        [int]$SpawnCount = 0,
        $Record = $null,
        [string]$Kind = '',
        [string]$RunId = ''
    )
    return [pscustomobject]@{
        Ok           = $Ok
        ExitCode     = $ExitCode
        Message      = $Message
        StoppedCount = $StoppedCount
        SpawnCount   = $SpawnCount
        Record       = $Record
        Kind         = $Kind
        RunId        = $RunId
    }
}

function New-StackRunRecord {
    param($Context)
    $handle = Enter-StackLock -Context $Context
    try {
        $parsed = Read-StackRegistry $Context
        if ($parsed.Kind -eq 'Legacy') {
            return New-StackResult -Ok $false -ExitCode 1 -Kind 'Legacy' -Message 'Refusing to start: a legacy numeric PID registry exists. It does not grant stop permission.'
        }
        if ($parsed.Kind -eq 'Malformed') {
            return New-StackResult -Ok $false -ExitCode 1 -Kind 'Malformed' -Message ("Refusing to start: stack registry is malformed ({0}). It does not grant stop permission." -f $parsed.Error)
        }
        if ($parsed.Kind -eq 'Ok') {
            $existing = $parsed.Record
            $busy = ($existing.state -eq 'starting' -or $existing.state -eq 'running' -or @($existing.services).Count -gt 0)
            if ($busy) {
                return New-StackResult -Ok $false -ExitCode 1 -Kind 'Exists' -Message 'Refusing to start: a stack registry already exists. Run stop-stack.ps1.' -Record $existing -RunId $existing.runId
            }
        }
        $generation = [int64]1
        if ($parsed.Kind -eq 'Ok') {
            $generation = [int64]$parsed.Record.generation + 1
        }
        $record = [pscustomobject]@{
            schemaVersion = 1
            runId         = [guid]::NewGuid().ToString('N')
            generation    = $generation
            state         = 'starting'
            services      = @()
        }
        Write-StackRegistry -Context $Context -Record $record
        return New-StackResult -Ok $true -ExitCode 0 -Kind 'Ok' -Message 'generation created' -Record $record -RunId $record.runId
    }
    finally {
        Exit-StackLock -Context $Context -Handle $handle
    }
}

function Set-StackRunCancelled {
    param($Context, [string]$RunId)
    $handle = Enter-StackLock -Context $Context
    try {
        $parsed = Read-StackRegistry $Context
        if ($parsed.Kind -ne 'Ok') { return $parsed }
        if ([string]$parsed.Record.runId -ne [string]$RunId) { return $parsed }
        $parsed.Record.state = 'cancelled'
        Write-StackRegistry -Context $Context -Record $parsed.Record
        return $parsed
    }
    finally {
        Exit-StackLock -Context $Context -Handle $handle
    }
}

function Set-StackRunRunning {
    param($Context, [string]$RunId, [int64]$Generation)
    $handle = Enter-StackLock -Context $Context
    try {
        $parsed = Read-StackRegistry $Context
        if ($parsed.Kind -ne 'Ok') {
            throw 'stack registry is no longer readable for running submit'
        }
        if ([string]$parsed.Record.runId -ne [string]$RunId -or [int64]$parsed.Record.generation -ne [int64]$Generation) {
            throw 'stack generation changed during running submit'
        }
        if ([string]$parsed.Record.state -ne 'starting') {
            throw 'running submit requires state starting'
        }
        $names = @()
        foreach ($svc in @($parsed.Record.services)) {
            $names += [string]$svc.service
        }
        foreach ($need in @('gateway', 'game', 'town')) {
            $c = 0
            foreach ($n in $names) {
                if ($n -eq $need) { $c += 1 }
            }
            if ($c -ne 1) {
                throw ("running submit requires unique {0} registration" -f $need)
            }
        }
        if (@($names).Count -ne 3) {
            throw 'running submit requires exactly three services'
        }
        $parsed.Record.state = 'running'
        Write-StackRegistry -Context $Context -Record $parsed.Record
    }
    finally {
        Exit-StackLock -Context $Context -Handle $handle
    }
}

function Wait-StackProcessLimited {
    param($Context, $Process)
    if ($null -eq $Process) { return }
    $ms = 5000
    if ($null -ne $Context.PSObject.Properties['WaitExitTimeoutMs'] -and $null -ne $Context.WaitExitTimeoutMs) {
        $ms = [int]$Context.WaitExitTimeoutMs
    }
    if ($ms -le 0) { $ms = 5000 }
    Add-StackRuntimeEvent $Context.Runtime 'wait-exit'
    & $Context.Runtime.WaitProcessObject $Process $ms
}

function Wait-StackServiceInRegistry {
    param($Context, [string]$RunId, [int64]$Generation, [string]$ServiceName)
    $timeout = 30
    if ($null -ne $Context.PSObject.Properties['RegistryWaitTimeoutSeconds'] -and $null -ne $Context.RegistryWaitTimeoutSeconds) {
        $timeout = [double]$Context.RegistryWaitTimeoutSeconds
    }
    $deadline = ([datetime](& $Context.Runtime.UtcNow)).AddSeconds([Math]::Max(0, $timeout))
    while ($true) {
        $parsed = Read-StackRegistry $Context
        if ($parsed.Kind -eq 'Ok' -and [string]$parsed.Record.runId -eq [string]$RunId -and [int64]$parsed.Record.generation -eq [int64]$Generation) {
            if ([string]$parsed.Record.state -eq 'cancelled') {
                return $false
            }
            foreach ($svc in @($parsed.Record.services)) {
                if ([string]$svc.service -eq [string]$ServiceName) { return $true }
            }
        }
        $now = [datetime](& $Context.Runtime.UtcNow)
        if ($timeout -le 0 -or $now -ge $deadline) {
            return $false
        }
        & $Context.Runtime.SleepSeconds 0.05
    }
}

function Stop-StackHeldProcess {
    param($Context, $Held)
    Add-StackRuntimeEvent $Context.Runtime 'held-stop'
    $live = Read-StackIdentityFromProcess $Held.Process
    if ($live.Kind -eq 'Exited') {
        return [pscustomobject]@{ Cleared = $true; Killed = $false; Reason = 'exited' }
    }
    if ($live.Kind -eq 'Unreadable' -or $live.Kind -ne 'Live') {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'unreadable' }
    }
    if ($Held.ExePath -and -not (Test-StackExePathEqual $live.ExePath $Held.ExePath)) {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'path-mismatch' }
    }
    if ($Held.StartTicks -and ([int64]$live.StartTicks -ne [int64]$Held.StartTicks)) {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'pid-reuse' }
    }
    try {
        & $Context.Runtime.StopProcessObject $Held.Process
        return [pscustomobject]@{ Cleared = $true; Killed = $true; Reason = 'stopped' }
    } catch {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'stop-failed' }
    }
}

function Stop-StackServiceRecord {
    param($Context, $ServiceRecord)
    $name = [string]$ServiceRecord.service
    $expected = Get-StackExpectedExePath -Context $Context -ServiceName $name
    if ([string]::IsNullOrWhiteSpace($expected)) {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'unauthorized-service' }
    }
    if (-not (Test-StackExePathEqual ([string]$ServiceRecord.exePath) $expected)) {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'unauthorized-path' }
    }
    $childPid = [int]$ServiceRecord.pid
    try {
        $proc = & $Context.Runtime.GetProcessById $childPid
    } catch {
        if (Test-StackProcessNotFound $_) {
            return [pscustomobject]@{ Cleared = $true; Killed = $false; Reason = 'exited' }
        }
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'unreadable' }
    }
    $live = Read-StackIdentityFromProcess $proc
    if ($live.Kind -eq 'Exited') {
        return [pscustomobject]@{ Cleared = $true; Killed = $false; Reason = 'exited' }
    }
    if ($live.Kind -eq 'Unreadable') {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'unreadable' }
    }
    if (-not (Test-StackExePathEqual $live.ExePath $ServiceRecord.exePath)) {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'path-mismatch' }
    }
    if (-not (Test-StackExePathEqual $live.ExePath $expected)) {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'unauthorized-path' }
    }
    if ([int64]$live.StartTicks -ne [int64](ConvertTo-StackInt64Ticks $ServiceRecord.startTicks)) {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'pid-reuse' }
    }
    try {
        & $Context.Runtime.StopProcessObject $proc
        return [pscustomobject]@{ Cleared = $true; Killed = $true; Reason = 'stopped' }
    } catch {
        return [pscustomobject]@{ Cleared = $false; Killed = $false; Reason = 'stop-failed' }
    }
}

function Invoke-StackStartFailureCleanup {
    param($Context, $Run, $Held)
    $snapshot = @()
    $generation = [int64]$Run.generation
    $failed = $false
    $clearedKeys = New-Object System.Collections.ArrayList
    $handle = $null
    try {
        $handle = Enter-StackLock -Context $Context
        $parsed = Read-StackRegistry $Context
        if ($parsed.Kind -eq 'Ok' -and [string]$parsed.Record.runId -eq [string]$Run.runId) {
            $generation = [int64]$parsed.Record.generation
            $snapshot = @($parsed.Record.services)
            $parsed.Record.state = 'cancelled'
            try {
                Write-StackRegistry -Context $Context -Record $parsed.Record
            } catch {
                Add-StackRuntimeEvent $Context.Runtime 'cancel-write-failed'
            }
        }
    } catch {
        Add-StackRuntimeEvent $Context.Runtime 'cancel-write-failed'
    } finally {
        Exit-StackLock -Context $Context -Handle $handle
        # Creator-held identities are observed. Registry stop is only for
        # registered-unobserved records. Skip snapshot retry for held keys so
        # stop-failed / unreadable / mismatch are not StopProcess'd twice.
        # Do not put those keys in clearedKeys: the record must stay.
        $heldKeys = New-Object System.Collections.ArrayList
        foreach ($item in @(Get-StackItemsInStopOrder $Held)) {
            if ($null -eq $item) { continue }
            $key = Get-StackIdentityKey $item $generation
            [void]$heldKeys.Add($key)
            $outcome = Stop-StackHeldProcess -Context $Context -Held $item
            if ($outcome.Cleared) {
                [void]$clearedKeys.Add($key)
                Wait-StackProcessLimited -Context $Context -Process $item.Process
            } else {
                $failed = $true
            }
        }
        foreach ($svc in @(Get-StackItemsInStopOrder $snapshot)) {
            $key = Get-StackIdentityKey $svc $generation
            if ($clearedKeys.Contains($key)) { continue }
            if ($heldKeys.Contains($key)) { continue }
            $outcome = Stop-StackServiceRecord -Context $Context -ServiceRecord $svc
            if ($outcome.Cleared) {
                [void]$clearedKeys.Add($key)
            } else {
                $failed = $true
            }
        }
    }
    $handle = Enter-StackLock -Context $Context
    try {
        $parsed = Read-StackRegistry $Context
        if ($parsed.Kind -ne 'Ok') { return }
        if ([string]$parsed.Record.runId -ne [string]$Run.runId) { return }
        $remain = @()
        foreach ($svc in @($parsed.Record.services)) {
            $key = Get-StackIdentityKey $svc ([int64]$parsed.Record.generation)
            if ($clearedKeys.Contains($key)) { continue }
            $remain += $svc
        }
        $parsed.Record.services = $remain
        $parsed.Record.state = 'cancelled'
        if (@($remain).Count -eq 0 -and -not $failed) {
            Remove-StackRegistryFile $Context
        } else {
            try {
                Write-StackRegistry -Context $Context -Record $parsed.Record
            } catch {
                Add-StackRuntimeEvent $Context.Runtime 'cancel-write-failed'
            }
        }
    }
    finally {
        Exit-StackLock -Context $Context -Handle $handle
    }
}

function Start-StackServiceForRun {
    param(
        $Context,
        [string]$RunId,
        [int64]$Generation,
        [string]$ServiceName
    )
    $createdProcess = $null
    $verifiedHeld = $null
    $result = $null
    $handle = $null
    try {
        $handle = Enter-StackLock -Context $Context
        $parsed = Read-StackRegistry $Context
        $record = $null
        if ($parsed.Kind -eq 'Ok') { $record = $parsed.Record }
        $active = Test-StackRunStarting -Context $Context -RunId $RunId -Generation $Generation -Record $record
        if ($null -ne $Context.Runtime.AfterCheck) {
            & $Context.Runtime.AfterCheck $Context $ServiceName
        }
        if (-not $active) {
            $result = [pscustomobject]@{ Ok = $false; Late = $true; Held = $null; Message = 'Late start window: generation is no longer starting; not spawning.' }
        } else {
            $service = Get-StackServiceSpec -Context $Context -ServiceName $ServiceName
            if ($null -eq $service) {
                $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $null; Message = ("Unknown service '{0}'." -f $ServiceName) }
            } else {
                $dupSvc = $false
                foreach ($existing in @($record.services)) {
                    if ([string]$existing.service -eq [string]$ServiceName) {
                        $dupSvc = $true
                        break
                    }
                }
                if ($dupSvc) {
                    $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $null; Duplicate = $true; Message = ("Refusing to start: service {0} is already registered." -f $ServiceName) }
                } else {
                    $dup = @(& $Context.Runtime.FindByPath $service.ExePath)
                    if ($dup.Count -gt 0) {
                        $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $null; Duplicate = $true; Message = ("Refusing to start: an existing process already uses {0}. This discovery does not grant stop permission." -f $service.ExePath) }
                    } else {
                        $createdProcess = & $Context.Runtime.StartNative $service.ExePath @($service.Args) $Context.GameDir
                        $ident = Read-StackIdentityFromProcess $createdProcess
                        if ($ident.Kind -ne 'Live') {
                            $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $null; Unverified = $true; Message = ("Native child for {0} is not a live readable process" -f $ServiceName) }
                        } elseif (-not (Test-StackExePathEqual $ident.ExePath $service.ExePath)) {
                            $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $null; Unverified = $true; Message = ("Native child path does not match intended executable for {0}" -f $ServiceName) }
                        } else {
                            $verifiedHeld = [pscustomobject]@{
                                Service    = [string]$ServiceName
                                Process    = $createdProcess
                                Pid        = [int]$ident.Pid
                                ExePath    = [string]$ident.ExePath
                                StartTicks = [string]$ident.StartTicks
                            }
                            $svcRec = [pscustomobject]@{
                                service    = [string]$ServiceName
                                pid        = [int]$ident.Pid
                                exePath    = [string]$ident.ExePath
                                startTicks = [string]$ident.StartTicks
                            }
                            try {
                                $record.services = @($record.services) + @($svcRec)
                                Write-StackRegistry -Context $Context -Record $record
                                $result = [pscustomobject]@{ Ok = $true; Late = $false; Held = $verifiedHeld }
                            } catch {
                                $msg = [string]$_.Exception.Message
                                $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $verifiedHeld; WriteFailed = $true; Message = ("Failed to write stack registry ({0}). Cleaning up creator-held process identity. Start and disk write are not crash-atomic." -f $msg) }
                            }
                        }
                    }
                }
            }
        }
    } catch {
        $msg = [string]$_.Exception.Message
        if ([string]::IsNullOrWhiteSpace($msg)) { $msg = [string]$_ }
        $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $verifiedHeld; Message = $msg }
    } finally {
        if ($null -ne $handle) {
            Exit-StackLock -Context $Context -Handle $handle
        }
        if ($null -ne $result -and -not $result.Ok -and $null -ne $verifiedHeld) {
            $outcome = Stop-StackHeldProcess -Context $Context -Held $verifiedHeld
            if ($outcome.Cleared) {
                Wait-StackProcessLimited -Context $Context -Process $verifiedHeld.Process
            }
        }
    }
    if ($null -eq $result) {
        $result = [pscustomobject]@{ Ok = $false; Late = $false; Held = $null; Message = 'Start-StackServiceForRun produced no result' }
    }
    return $result
}

function Start-OwnedStack {
    param(
        $Context,
        [switch]$Windowed
    )
    $built = New-StackRunRecord -Context $Context
    if (-not $built.Ok) { return $built }
    $held = @()
    $spawned = 0
    try {
        foreach ($svc in @($Context.Services)) {
            if ($Windowed) {
                $request = [pscustomobject]@{
                    Context     = $Context
                    HelperPath  = [string]$Context.HelperPath
                    ServerRoot  = [string]$Context.ServerRoot
                    RunId       = [string]$built.Record.runId
                    Generation  = [int64]$built.Record.generation
                    ServiceName = [string]$svc.Name
                }
                [void](& $Context.Runtime.StartWindowWorker $request)
                $ready = Wait-StackServiceInRegistry -Context $Context -RunId $built.Record.runId -Generation $built.Record.generation -ServiceName $svc.Name
                if (-not $ready) {
                    throw ("Timed out waiting for {0} registry record. Persistent disk failure cannot guarantee cross-process cancel." -f $svc.Name)
                }
            } else {
                $one = Start-StackServiceForRun -Context $Context -RunId $built.Record.runId -Generation $built.Record.generation -ServiceName $svc.Name
                if ($null -ne $one.Held) { $held += $one.Held }
                if (-not $one.Ok) {
                    throw $one.Message
                }
            }
            $spawned += 1
            if ([double]$svc.DelaySeconds -gt 0) {
                & $Context.Runtime.SleepSeconds $svc.DelaySeconds
            }
        }
        Set-StackRunRunning -Context $Context -RunId $built.Record.runId -Generation $built.Record.generation
        $parsed = Read-StackRegistry $Context
        $pids = @()
        if ($parsed.Kind -eq 'Ok') {
            $pids = @($parsed.Record.services | ForEach-Object { $_.pid })
        }
        $msg = "Stack started. runId=$($built.Record.runId) nativePids=$($pids -join ', ')"
        Write-Host $msg
        return New-StackResult -Ok $true -ExitCode 0 -Kind 'Ok' -Message $msg -Record $built.Record -RunId $built.Record.runId -SpawnCount $spawned
    } catch {
        Invoke-StackStartFailureCleanup -Context $Context -Run $built.Record -Held $held
        $msg = [string]$_.Exception.Message
        if ([string]::IsNullOrWhiteSpace($msg)) { $msg = [string]$_ }
        Write-Host $msg
        return New-StackResult -Ok $false -ExitCode 1 -Kind 'Failed' -Message $msg -RunId $built.Record.runId -SpawnCount $spawned
    }
}

function Stop-OwnedStack {
    param($Context)
    $handle = Enter-StackLock -Context $Context
    $parsed = $null
    $toStop = @()
    $runId = ''
    $generation = [int64]0
    $cancelWriteFailed = $false
    try {
        $parsed = Read-StackRegistry $Context
        if ($parsed.Kind -eq 'Missing') {
            $msg = 'No stack registry; stopped 0 processes.'
            Write-Host $msg
            return New-StackResult -Ok $true -ExitCode 0 -Kind 'Missing' -Message $msg -StoppedCount 0
        }
        if ($parsed.Kind -eq 'Legacy') {
            $msg = 'Stack registry is a legacy numeric PID list; refusing to stop any process.'
            Write-Host $msg
            return New-StackResult -Ok $false -ExitCode 1 -Kind 'Legacy' -Message $msg -StoppedCount 0
        }
        if ($parsed.Kind -eq 'Malformed') {
            $msg = "Stack registry is malformed ({0}); refusing to stop any process." -f $parsed.Error
            Write-Host $msg
            return New-StackResult -Ok $false -ExitCode 1 -Kind 'Malformed' -Message $msg -StoppedCount 0
        }
        $runId = [string]$parsed.Record.runId
        $generation = [int64]$parsed.Record.generation
        $toStop = @(Get-StackItemsInStopOrder $parsed.Record.services)
        $parsed.Record.state = 'cancelled'
        try {
            Write-StackRegistry -Context $Context -Record $parsed.Record
        } catch {
            $cancelWriteFailed = $true
        }
    }
    finally {
        Exit-StackLock -Context $Context -Handle $handle
    }

    $clearedKeys = New-Object System.Collections.ArrayList
    $failed = @()
    foreach ($svc in $toStop) {
        $outcome = Stop-StackServiceRecord -Context $Context -ServiceRecord $svc
        if ($outcome.Cleared) {
            [void]$clearedKeys.Add((Get-StackIdentityKey $svc $generation))
        } else {
            $failed += [pscustomobject]@{ Service = $svc; Reason = $outcome.Reason }
            Write-Host ("Keeping registry record for {0} pid={1}: {2}" -f $svc.service, $svc.pid, $outcome.Reason)
        }
    }

    $handle = Enter-StackLock -Context $Context
    try {
        $latest = Read-StackRegistry $Context
        if ($latest.Kind -eq 'Ok' -and [string]$latest.Record.runId -eq $runId) {
            $remain = @()
            foreach ($svc in @($latest.Record.services)) {
                $key = Get-StackIdentityKey $svc ([int64]$latest.Record.generation)
                if ($clearedKeys.Contains($key)) { continue }
                $remain += $svc
            }
            $latest.Record.services = $remain
            $latest.Record.state = 'cancelled'
            if (@($remain).Count -eq 0 -and @($failed).Count -eq 0 -and -not $cancelWriteFailed) {
                Remove-StackRegistryFile $Context
            } else {
                try {
                    Write-StackRegistry -Context $Context -Record $latest.Record
                } catch {
                    $cancelWriteFailed = $true
                }
            }
        }
    }
    finally {
        Exit-StackLock -Context $Context -Handle $handle
    }

    $stoppedCount = [int]$clearedKeys.Count
    if (@($failed).Count -eq 0 -and -not $cancelWriteFailed) {
        $msg = "Stack stopped. Cleared $stoppedCount record(s)."
        Write-Host $msg
        return New-StackResult -Ok $true -ExitCode 0 -Kind 'Ok' -Message $msg -StoppedCount $stoppedCount -RunId $runId
    }
    $msg = "Stack stop failed. Cleared $stoppedCount record(s); remaining records were kept. Persistent disk failure cannot guarantee cross-process cancel."
    Write-Host $msg
    return New-StackResult -Ok $false -ExitCode 1 -Kind 'Failed' -Message $msg -StoppedCount $stoppedCount -RunId $runId
}
