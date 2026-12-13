#!/usr/bin/env pwsh
# Server-only stack ownership tests. No Pester. Does not start or stop real processes.
# Mounts run-stack-common.ps1 as a library; that file does not run cargo or spawn on import.
$ErrorActionPreference = 'Stop'
$env:AXMOL_STACK_TEST_RUNTIME = '1'

$common = Join-Path $PSScriptRoot '../../run-stack-common.ps1'
. $common

$script:Passed = 0
$script:Failed = 0
$script:Results = New-Object System.Collections.Generic.List[string]
$script:TestRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('axmol-stack-own-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $script:TestRoot | Out-Null

function Write-CaseResult {
    param([string]$Name, [bool]$Ok, [string]$Detail)
    if ($Ok) {
        $script:Passed += 1
        $line = "PASS $Name"
    } else {
        $script:Failed += 1
        $line = "FAIL $Name :: $Detail"
    }
    [void]$script:Results.Add($line)
    Write-Host $line
}

function Format-CaseFailure {
    param($Err)
    $msg = [string]$Err
    $ex = ''
    if ($null -ne $Err.Exception) { $ex = [string]$Err.Exception.Message }
    $pos = ''
    $loc = ''
    if ($null -ne $Err.InvocationInfo) {
        $pos = [string]$Err.InvocationInfo.PositionMessage
        $loc = 'ScriptName={0} Line={1}' -f [string]$Err.InvocationInfo.ScriptName, [int]$Err.InvocationInfo.ScriptLineNumber
    }
    $stack = [string]$Err.ScriptStackTrace
    return "ERROR=$msg`nException=$ex`n$loc`n$pos`nScriptStackTrace:`n$stack"
}

function Invoke-Case {
    param([string]$Name, [scriptblock]$Body)
    try {
        & $Body
        Write-CaseResult -Name $Name -Ok $true -Detail ''
    } catch {
        Write-CaseResult -Name $Name -Ok $false -Detail (Format-CaseFailure $_)
    }
}

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Assert-Equal {
    param($Actual, $Expected, [string]$Message)
    if ($Actual -ne $Expected) {
        throw "$Message expected=[$Expected] actual=[$Actual]"
    }
}

function New-FakeState {
    return [pscustomobject]@{
        Table          = New-Object 'System.Collections.Generic.Dictionary[int,object]'
        NextPid        = 1000
        SpawnCount     = 0
        SpawnPaths     = New-Object System.Collections.Generic.List[string]
        StopCalls      = 0
        WaitCalls      = 0
        WaitLiveCount  = 0
        LastWaitTimeoutMs = $null
        StopPaths      = New-Object System.Collections.Generic.List[string]
        WriteCount     = 0
        FailWriteOnce  = $false
        FailCancelledWriteOnce = $false
        FailRunningWriteOnce = $false
        FailStartAt    = -1
        StartUnreadable = $false
        Events         = New-Object System.Collections.Generic.List[string]
        Runtime        = $null
    }
}

function New-FakeProcessView {
    param($Rec)
    $o = New-Object PSObject
    $o | Add-Member NoteProperty Id $Rec.Id
    $o | Add-Member NoteProperty _Rec $Rec
    # Path/StartTime/HasExited must follow $Rec live. A spawn-time NoteProperty
    # Path would ignore a later Unreadable flip on the table record, so held
    # cleanup would still authorize StopProcess.
    $o | Add-Member ScriptProperty HasExited { $this._Rec.HasExited }
    $o | Add-Member ScriptProperty Path {
        if ($this._Rec.Unreadable) { throw 'unreadable path' }
        return $this._Rec.Path
    }
    $o | Add-Member ScriptProperty StartTime {
        if ($this._Rec.Unreadable) { throw 'unreadable start' }
        return $this._Rec.StartTime
    }
    return $o
}

function Add-FakeProcess {
    param($State, [string]$Path, [switch]$Unreadable, [switch]$StopFail, [datetime]$StartTime)
    $id = [int]$State.NextPid
    $State.NextPid = $id + 1
    if ($null -eq $StartTime -or $StartTime -eq [datetime]::MinValue) {
        $StartTime = [datetime]::SpecifyKind(([datetime]'2024-01-01T00:00:00'), 'Utc').AddSeconds($id)
    }
    $rec = [pscustomobject]@{
        Id         = $id
        Path       = $Path
        StartTime  = $StartTime
        HasExited  = $false
        Unreadable = [bool]$Unreadable
        StopFail   = [bool]$StopFail
        KillCount  = 0
    }
    $State.Table[$id] = $rec
    return New-FakeProcessView $rec
}

function New-FakeStackRuntime {
    param($State)
    $rt = [pscustomobject]@{
        LockHeld     = $false
        Events       = $State.Events
        AfterCheck   = $null
        LockWaiters  = New-Object System.Collections.Generic.List[scriptblock]
        GetProcessById = {
            param($Id)
            $nid = [int]$Id
            if (-not $State.Table.ContainsKey($nid)) {
                throw [System.Management.Automation.ItemNotFoundException]::new("Cannot find a process with the process identifier $nid.")
            }
            return (New-FakeProcessView $State.Table[$nid])
        }
        StopProcessObject = {
            param($Process)
            $State.StopCalls += 1
            $nid = [int]$Process.Id
            if (-not $State.Table.ContainsKey($nid)) { throw "unknown fake process $nid" }
            $rec = $State.Table[$nid]
            [void]$State.StopPaths.Add([string]$rec.Path)
            if ($rec.StopFail) { throw 'injected stop failure' }
            $rec.HasExited = $true
            $rec.KillCount += 1
        }
        WaitProcessObject = {
            param($Process, $TimeoutMs)
            $State.WaitCalls += 1
            $State.LastWaitTimeoutMs = $TimeoutMs
            if ($null -eq $Process) { return }
            $nid = 0
            try { $nid = [int]$Process.Id } catch { return }
            if ($State.Table.ContainsKey($nid) -and -not $State.Table[$nid].HasExited) {
                $State.WaitLiveCount += 1
            }
        }
        StartNative = {
            param($FilePath, $ArgumentList, $WorkingDirectory)
            $State.SpawnCount += 1
            [void]$State.SpawnPaths.Add([string]$FilePath)
            if ($State.FailStartAt -ge 0 -and $State.SpawnCount -eq $State.FailStartAt) {
                throw "injected start failure for $FilePath"
            }
            $unreadable = [bool]$State.StartUnreadable
            return (Add-FakeProcess -State $State -Path ([string]$FilePath) -Unreadable:$unreadable)
        }
        FindByPath = {
            param($ExePath)
            $found = @()
            foreach ($rec in @($State.Table.Values)) {
                if ($rec.HasExited) { continue }
                if (Test-StackExePathEqual $rec.Path $ExePath) {
                    $found += New-FakeProcessView $rec
                }
            }
            return @($found)
        }
        OpenExclusive = {
            param($Path)
            $dir = Split-Path -Parent $Path
            if ($dir -and -not (Test-Path -LiteralPath $dir)) {
                New-Item -ItemType Directory -Force -Path $dir | Out-Null
            }
            return [System.IO.File]::Open(
                [string]$Path,
                [System.IO.FileMode]::OpenOrCreate,
                [System.IO.FileAccess]::ReadWrite,
                [System.IO.FileShare]::None
            )
        }
        SleepSeconds = { param($Seconds) }
        UtcNow = { [datetime]::UtcNow }
        TestPath = { param($Path) Test-Path -LiteralPath $Path }
        ReadText = { param($Path) [System.IO.File]::ReadAllText($Path) }
        WriteText = {
            param($Path, $Text)
            $State.WriteCount += 1
            if ($State.FailWriteOnce) {
                $State.FailWriteOnce = $false
                throw 'injected write fail'
            }
            if ($State.FailCancelledWriteOnce -and ([string]$Text -match '"state":\s*"cancelled"')) {
                $State.FailCancelledWriteOnce = $false
                throw 'injected cancelled write fail'
            }
            if ($State.FailRunningWriteOnce -and ([string]$Text -match '"state":\s*"running"')) {
                $State.FailRunningWriteOnce = $false
                throw 'injected running write fail'
            }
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
            $one = Start-StackServiceForRun -Context $Request.Context -RunId $Request.RunId -Generation ([int64]$Request.Generation) -ServiceName $Request.ServiceName
            return [pscustomobject]@{ WrapperId = 900000; Result = $one }
        }
    }
    $State.Runtime = $rt
    return $rt
}

function New-TestContext {
    param($State)
    $root = Join-Path $script:TestRoot ([guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $root | Out-Null
    $rt = New-FakeStackRuntime -State $State
    Set-StackRuntime $rt
    $ctx = New-StackContext -ServerRoot $root -Runtime $rt
    foreach ($svc in @($ctx.Services)) { $svc.DelaySeconds = 0 }
    $ctx.RegistryWaitTimeoutSeconds = 0
    $ctx.WaitExitTimeoutMs = 250
    return $ctx
}

function Get-LiveKillCount {
    param($State)
    $n = 0
    foreach ($rec in @($State.Table.Values)) { $n += [int]$rec.KillCount }
    return $n
}

function Read-TestRegistry {
    param($Context)
    return Read-StackRegistry $Context
}

try {
    Invoke-Case 'missing_registry_stops_zero' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $r = Stop-OwnedStack -Context $ctx
        Assert-Equal $r.ExitCode 0 'stop exit'
        Assert-Equal $r.StoppedCount 0 'stopped count'
        Assert-Equal $r.Kind 'Missing' 'kind'
        Assert-Equal $state.StopCalls 0 'no kill'
    }

    Invoke-Case 'legacy_numeric_registry_stops_zero' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        [System.IO.File]::WriteAllText($ctx.LegacyPidPath, "111`n222`n")
        $r = Stop-OwnedStack -Context $ctx
        Assert-Equal $r.ExitCode 1 'stop exit'
        Assert-Equal $r.StoppedCount 0 'stopped count'
        Assert-Equal $r.Kind 'Legacy' 'kind'
        Assert-Equal $state.StopCalls 0 'no kill'
        Assert-True (Test-Path -LiteralPath $ctx.LegacyPidPath) 'legacy file kept'
    }

    Invoke-Case 'malformed_registry_stops_zero' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        [System.IO.File]::WriteAllText($ctx.RegistryPath, '{"schemaVersion":2,"runId":"x","generation":1,"state":"running","services":[]}')
        $r = Stop-OwnedStack -Context $ctx
        Assert-Equal $r.ExitCode 1 'stop exit'
        Assert-Equal $r.StoppedCount 0 'stopped count'
        Assert-Equal $r.Kind 'Malformed' 'kind'
        Assert-Equal $state.StopCalls 0 'no kill'
        Assert-True (Test-Path -LiteralPath $ctx.RegistryPath) 'malformed file kept'
    }

    Invoke-Case 'legacy_numeric_start_refuses_without_kill' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        [System.IO.File]::WriteAllText($ctx.LegacyPidPath, "111`n222`n")
        $r = Start-OwnedStack -Context $ctx
        Assert-Equal $r.ExitCode 1 'start exit'
        Assert-Equal $r.Kind 'Legacy' 'kind'
        Assert-Equal $state.SpawnCount 0 'no spawn'
        Assert-Equal $state.StopCalls 0 'no kill'
    }

    Invoke-Case 'malformed_start_refuses_without_kill' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        [System.IO.File]::WriteAllText($ctx.RegistryPath, '{not-json')
        $r = Start-OwnedStack -Context $ctx
        Assert-Equal $r.ExitCode 1 'start exit'
        Assert-Equal $r.Kind 'Malformed' 'kind'
        Assert-Equal $state.SpawnCount 0 'no spawn'
        Assert-Equal $state.StopCalls 0 'no kill'
    }

    Invoke-Case 'normal_register_and_stop_verified_identity' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 0 'start exit'
        Assert-Equal $state.SpawnCount 3 'spawned 3'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal $parsed.Kind 'Ok' 'registry kind'
        Assert-Equal @($parsed.Record.services).Count 3 'three records'
        Assert-Equal $parsed.Record.state 'running' 'running'
        $nativePids = @($parsed.Record.services | ForEach-Object { [int]$_.pid })
        Assert-True ($nativePids -notcontains 900000) 'wrapper pid not stored'
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 0 'stop exit'
        Assert-Equal $stop.StoppedCount 3 'stopped 3'
        Assert-Equal (Get-LiveKillCount $state) 3 'killed 3'
        Assert-True (-not (Test-Path -LiteralPath $ctx.RegistryPath)) 'registry removed'
    }

    Invoke-Case 'pid_reuse_does_not_stop_and_keeps_record' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        Assert-Equal (Start-OwnedStack -Context $ctx).ExitCode 0 'start'
        foreach ($rec in @($state.Table.Values)) {
            $rec.StartTime = $rec.StartTime.AddHours(1)
        }
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 1 'stop exit'
        Assert-Equal $stop.StoppedCount 0 'stopped 0'
        Assert-Equal (Get-LiveKillCount $state) 0 'no kill'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal $parsed.Kind 'Ok' 'kept'
        Assert-Equal @($parsed.Record.services).Count 3 'three kept'
    }

    Invoke-Case 'path_mismatch_does_not_stop_and_keeps_record' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        Assert-Equal (Start-OwnedStack -Context $ctx).ExitCode 0 'start'
        foreach ($rec in @($state.Table.Values)) {
            $rec.Path = [string]$rec.Path + '.other'
        }
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 1 'stop exit'
        Assert-Equal $stop.StoppedCount 0 'stopped 0'
        Assert-Equal (Get-LiveKillCount $state) 0 'no kill'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal @($parsed.Record.services).Count 3 'kept'
    }

    Invoke-Case 'unreadable_identity_does_not_stop_and_keeps_record' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        Assert-Equal (Start-OwnedStack -Context $ctx).ExitCode 0 'start'
        foreach ($rec in @($state.Table.Values)) { $rec.Unreadable = $true }
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 1 'stop exit'
        Assert-Equal $stop.StoppedCount 0 'stopped 0'
        Assert-Equal (Get-LiveKillCount $state) 0 'no kill'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal @($parsed.Record.services).Count 3 'kept'
    }

    Invoke-Case 'exited_process_removes_record_without_kill' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        Assert-Equal (Start-OwnedStack -Context $ctx).ExitCode 0 'start'
        $ids = @($state.Table.Keys)
        foreach ($id in $ids) { [void]$state.Table.Remove([int]$id) }
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 0 'stop exit'
        Assert-Equal $stop.StoppedCount 3 'cleared 3'
        Assert-Equal $state.StopCalls 0 'no kill'
        Assert-True (-not (Test-Path -LiteralPath $ctx.RegistryPath)) 'registry removed'
    }

    Invoke-Case 'partial_start_cancels_generation_and_cleans_held_children' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $state.FailStartAt = 2
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.SpawnCount 2 'gateway spawned, game failed'
        Assert-Equal (Get-LiveKillCount $state) 1 'held gateway cleaned'
        $parsed = Read-TestRegistry $ctx
        Assert-True ($parsed.Kind -eq 'Missing') 'cancelled empty registry removed'
    }

    Invoke-Case 'write_fail_cleans_via_creator_held_identity' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $ctx.Runtime.AfterCheck = {
            param($Context, $ServiceName)
            $state.FailWriteOnce = $true
        }
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-True ($start.Message -match 'not crash-atomic') 'does not claim crash-atomic'
        Assert-Equal $state.SpawnCount 1 'one spawn'
        Assert-Equal (Get-LiveKillCount $state) 1 'held child cleaned'
        Assert-Equal $state.LastWaitTimeoutMs $ctx.WaitExitTimeoutMs 'creator cleanup uses the configured timeout'
        $parsed = Read-TestRegistry $ctx
        Assert-True ($parsed.Kind -eq 'Missing') 'no leftover live generation'
    }

    Invoke-Case 'same_lock_aftercheck_queued_cancel_does_not_bypass_json' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $ctx.Runtime.AfterCheck = {
            param($Context, $ServiceName)
            Assert-True ([bool]$Context.Runtime.LockHeld) 'aftercheck under lock'
            $textBefore = [System.IO.File]::ReadAllText($Context.RegistryPath)
            $parsed = Read-StackRegistry $Context
            $rid = [string]$parsed.Record.runId
            [void]$Context.Runtime.LockWaiters.Add({
                [void](Set-StackRunCancelled -Context $Context -RunId $rid)
            }.GetNewClosure())
            $textAfter = [System.IO.File]::ReadAllText($Context.RegistryPath)
            Assert-Equal $textBefore $textAfter 'aftercheck must not rewrite registry JSON'
        }
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.SpawnCount 1 'first service spawned under the same lock before queued cancel'
        Assert-True ((Get-LiveKillCount $state) -ge 1) 'queued cancel cleaned the registered child'
        Assert-Equal $state.WaitLiveCount 0 'no wait on live'
    }

    Invoke-Case 'timeout_then_late_worker_zero_spawn' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $ctx.Runtime.StartWindowWorker = {
            param($Request)
            return [pscustomobject]@{ WrapperId = 1 }
        }
        $ctx.RegistryWaitTimeoutSeconds = 0
        $start = Start-OwnedStack -Context $ctx -Windowed
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-True ($start.Message -match 'Timed out') 'timeout'
        Assert-Equal $state.SpawnCount 0 'timeout spawned nothing'
        $one = Start-StackServiceForRun -Context $ctx -RunId $start.RunId -Generation 1 -ServiceName 'gateway'
        Assert-Equal $one.Ok $false 'late worker refused'
        Assert-True ([bool]$one.Late) 'late'
        Assert-Equal $state.SpawnCount 0 'late worker zero spawn'
        Assert-Equal $state.StopCalls 0 'no kill'
    }

    Invoke-Case 'registry_and_cancel_write_fail_verifiedheld_still_cleanup' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $ctx.Runtime.AfterCheck = {
            param($Context, $ServiceName)
            $state.FailWriteOnce = $true
            $state.FailCancelledWriteOnce = $true
        }
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.SpawnCount 1 'one spawn'
        Assert-Equal (Get-LiveKillCount $state) 1 'verifiedHeld cleaned after both writes failed'
        $cancelFail = @($state.Events | Where-Object { $_ -like 'cancel-write-failed*' })
        Assert-True ($cancelFail.Count -ge 1) 'cancel write failure recorded'
        Assert-Equal $state.WaitLiveCount 0 'no wait on live'
        Assert-True ($state.LastWaitTimeoutMs -gt 0) 'wait is limited'
    }

    Invoke-Case 'unreadable_create_noheld_zero_kill_zero_wait' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $state.StartUnreadable = $true
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.SpawnCount 1 'one spawn'
        Assert-Equal $state.StopCalls 0 'unverified create must not kill'
        Assert-Equal $state.WaitCalls 0 'unverified create must not wait'
        Assert-Equal (Get-LiveKillCount $state) 0 'no kill'
    }

    Invoke-Case 'sequential_duplicate_start_refuses' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $first = Start-OwnedStack -Context $ctx
        Assert-Equal $first.ExitCode 0 'first start'
        $spawned = $state.SpawnCount
        $second = Start-OwnedStack -Context $ctx
        Assert-Equal $second.ExitCode 1 'second start'
        Assert-Equal $second.Kind 'Exists' 'exists'
        Assert-Equal $state.SpawnCount $spawned 'second did not spawn'
        Assert-Equal (Get-LiveKillCount $state) 0 'did not stop first run'
    }

    Invoke-Case 'same_path_existing_refuses_start_without_stop_permission' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $seed = Add-FakeProcess -State $state -Path $ctx.GatewayExe
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-True ($start.Message -match 'does not grant stop permission') 'no stop permission'
        Assert-Equal $state.SpawnCount 0 'no spawn'
        Assert-Equal $seed._Rec.KillCount 0 'seed not killed'
        Assert-Equal $state.StopCalls 0 'no stop calls'
    }

    Invoke-Case 'quoting_payload_roundtrip_preserves_paths' {
        $helper = '/tmp/dir with space/"quote''s"/run-stack-common.ps1'
        $root = '/tmp/work dir/"x"'
        $runId = 'run-with ''single'' and "double" and $var and `backtick`'
        $pwsh = '/tmp/pwsh with space/"x"/pwsh'
        $win = New-StackWindowWorkerCommand -HelperPath $helper -ServerRoot $root -RunId $runId -Generation 4 -ServiceName 'gateway' -PwshPath $pwsh
        Assert-Equal $win.FilePath $pwsh 'windows file path is current pwsh'
        Assert-True (-not $win.EncodedCommand.Contains($helper)) 'encoded command hides helper'
        Assert-True (-not $win.ArgumentList[-1].Contains($helper)) 'argument list hides helper'
        $decodedWorker = ConvertFrom-StackPowerShellEncodedCommand $win.EncodedCommand
        Assert-True ($decodedWorker.Contains('Start-StackServiceForRun')) 'worker calls unified entry'
        Assert-True (-not $decodedWorker.Contains($helper)) 'worker script uses payload b64 not raw helper'
        Assert-True ($decodedWorker -notmatch 'handshake') 'no handshake'
        $payload = ConvertFrom-StackWindowWorkerPayload $win.PayloadBase64
        Assert-Equal $payload.HelperPath $helper 'payload helper'
        Assert-Equal $payload.ServerRoot $root 'payload root'
        Assert-Equal $payload.RunId $runId 'payload runId'
        Assert-Equal $payload.Generation 4 'payload generation'
        Assert-Equal $payload.ServiceName 'gateway' 'payload service'
        $mac = New-StackMacWindowCommand -HelperPath $helper -ServerRoot $root -RunId $runId -Generation 4 -ServiceName 'gateway' -PwshPath $pwsh
        Assert-True (-not $mac.Osascript.Contains($helper)) 'osascript hides helper'
        Assert-True (-not $mac.Command.Contains($helper)) 'osascript command hides helper'
        Assert-True (-not $mac.BashWorker.Contains($helper)) 'bash worker uses field b64'
        Assert-True (-not $mac.BashWorker.Contains($pwsh)) 'bash worker uses pwsh b64'
        Assert-True ($mac.BashWorker.Contains('EncodedCommand')) 'mac bash starts pwsh EncodedCommand'
        Assert-True ($mac.BashWorker -notmatch 'gateway/gateway.toml') 'mac bash does not spawn the service exe'
        $roundHelper = ConvertFrom-StackUtf8Base64 (ConvertTo-StackUtf8Base64 $helper)
        Assert-Equal $roundHelper $helper 'utf8 b64 helper'
        $roundRun = ConvertFrom-StackUtf8Base64 (ConvertTo-StackUtf8Base64 $runId)
        Assert-Equal $roundRun $runId 'utf8 b64 runId'
    }

    Invoke-Case 'background_host_extension_matches_platform' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $suffix = Get-StackExeSuffix
        if (Test-StackIsWindows) {
            Assert-Equal $suffix '.exe' 'windows suffix'
        } else {
            Assert-Equal $suffix '' 'non-windows suffix'
        }
        Assert-Equal $ctx.ExeSuffix $suffix 'context suffix'
        Assert-True ($ctx.GatewayExe.EndsWith("gateway$suffix")) 'gateway name'
        Assert-True ($ctx.GameExe.EndsWith("game$suffix")) 'game name'
        Assert-True ($ctx.TownExe.EndsWith("town$suffix")) 'town name'
        $expectedBin = Join-Path (Join-Path $ctx.GameDir 'target') 'debug'
        Assert-Equal $ctx.BinDir $expectedBin 'bin dir uses Join-Path not backslash'
        Assert-True ($ctx.GatewayExe.StartsWith($expectedBin)) 'exe under bin'
    }

    Invoke-Case 'window_worker_waits_for_held_process_before_exit_prompt' {
        # Run the generated command in an isolated in-process runspace with no native or console operations.
        $helper = Join-Path $script:TestRoot 'fake-window-helper.ps1'
        [System.IO.File]::WriteAllText($helper, @'
$events = [System.Collections.Generic.List[string]]::new()
function New-StackContext { param($ServerRoot) return @{} }
function Start-StackServiceForRun {
    param($Context, $RunId, $Generation, $ServiceName)
    $child = [pscustomobject]@{ Events = $events }
    $child | Add-Member ScriptMethod WaitForExit {
        if ($args.Count -ne 0) { throw 'The window must wait without a timeout.' }
        $this.Events.Add('wait-returned')
    }
    return [pscustomobject]@{ Ok = $true; Held = [pscustomobject]@{ Process = $child } }
}
function Wait-StackProcessLimited { throw 'Cleanup wait used for a running service.' }
function Write-Host {
    param($Object, $ForegroundColor)
    if ($Object -like 'Process exited.*') { $events.Add('exit-message') }
}
function Read-Host { $events.Add('prompt') }
'@)
        $win = New-StackWindowWorkerCommand -HelperPath $helper -ServerRoot $script:TestRoot -RunId 'test' -Generation 1 -ServiceName 'gateway' -PwshPath 'unused'
        $worker = ConvertFrom-StackPowerShellEncodedCommand $win.EncodedCommand
        $runner = [PowerShell]::Create()
        try {
            $events = $runner.AddScript($worker + "`n" + '$events').Invoke()
            Assert-True (-not $runner.HadErrors) ($runner.Streams.Error -join "`n")
            Assert-Equal ($events -join ',') 'wait-returned,exit-message,prompt' 'worker exit order'
        } finally {
            $runner.Dispose()
        }
    }

    Invoke-Case 'window_worker_wrapper_pid_is_not_registry_identity' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $start = Start-OwnedStack -Context $ctx -Windowed
        Assert-Equal $start.ExitCode 0 'start exit'
        $parsed = Read-TestRegistry $ctx
        foreach ($svc in @($parsed.Record.services)) {
            Assert-True ([int]$svc.pid -lt 900000) 'native pid registered'
            Assert-True ([int]$svc.pid -ge 1000) 'fake native range'
        }
        Assert-Equal @($parsed.Record.services).Count 3 'three natives'
        Assert-Equal $parsed.Record.state 'running' 'running'
    }

    Invoke-Case 'lock_released_before_wait_exit' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $state.FailStartAt = 2
        [void](Start-OwnedStack -Context $ctx)
        $waits = @($state.Events | Where-Object { $_ -like 'wait-exit*' })
        Assert-True ($waits.Count -ge 1) 'wait recorded'
        foreach ($w in $waits) {
            Assert-True ($w -match 'lockHeld=False') "wait outside lock: $w"
        }
        $heldStops = @($state.Events | Where-Object { $_ -like 'held-stop*' })
        foreach ($h in $heldStops) {
            Assert-True ($h -match 'lockHeld=False') "held stop outside lock: $h"
        }
        Assert-True ($state.LastWaitTimeoutMs -gt 0) 'wait is limited'
    }

    Invoke-Case 'stop_failure_keeps_record' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        Assert-Equal (Start-OwnedStack -Context $ctx).ExitCode 0 'start'
        foreach ($rec in @($state.Table.Values)) { $rec.StopFail = $true }
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 1 'stop exit'
        Assert-Equal $stop.StoppedCount 0 'stopped 0'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal @($parsed.Record.services).Count 3 'kept'
        foreach ($rec in @($state.Table.Values)) {
            Assert-Equal $rec.HasExited $false 'still live'
        }
    }

    Invoke-Case 'held_unreadable_cleanup_does_not_kill_or_wait' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $ctx.Runtime.AfterCheck = {
            param($Context, $ServiceName)
            if ($ServiceName -eq 'game') {
                foreach ($rec in @($state.Table.Values)) { $rec.Unreadable = $true }
            }
        }
        $state.FailStartAt = 2
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.SpawnCount 2 'gateway spawned, game failed'
        Assert-Equal $state.StopCalls 0 'unreadable held must not reach StopProcess'
        Assert-Equal $state.WaitCalls 0 'unreadable held must not WaitForExit'
        Assert-Equal $state.WaitLiveCount 0 'no wait on live'
        Assert-Equal (Get-LiveKillCount $state) 0 'no kill'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal $parsed.Kind 'Ok' 'identity kept'
        Assert-Equal @($parsed.Record.services).Count 1 'gateway record kept'
    }

    Invoke-Case 'cancel_write_fail_still_cleans_held' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $state.FailStartAt = 2
        $state.FailCancelledWriteOnce = $true
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.SpawnCount 2 'gateway spawned, game failed'
        Assert-Equal (Get-LiveKillCount $state) 1 'held gateway cleaned after cancel write fail'
        $cancelFail = @($state.Events | Where-Object { $_ -like 'cancel-write-failed*' })
        Assert-True ($cancelFail.Count -ge 1) 'cancel write failure recorded'
        Assert-Equal $state.WaitLiveCount 0 'wait only after stop marked exited'
    }

    Invoke-Case 'stop_failed_held_does_not_wait' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $ctx.Runtime.AfterCheck = {
            param($Context, $ServiceName)
            if ($ServiceName -eq 'game') {
                foreach ($rec in @($state.Table.Values)) { $rec.StopFail = $true }
            }
        }
        $state.FailStartAt = 2
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.StopCalls 1 'stop attempted'
        Assert-Equal (Get-LiveKillCount $state) 0 'stop failed, not killed'
        Assert-Equal $state.WaitCalls 0 'stop-failed must not WaitForExit'
        Assert-Equal $state.WaitLiveCount 0 'no wait on live'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal $parsed.Kind 'Ok' 'record kept'
        Assert-Equal @($parsed.Record.services).Count 1 'gateway kept'
        foreach ($rec in @($state.Table.Values)) {
            Assert-Equal $rec.HasExited $false 'still live'
        }
    }

    Invoke-Case 'legal_schema_wrong_path_does_not_authorize_stop' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $evilPath = Join-Path $ctx.ServerRoot 'not-a-stack-exe'
        $proc = Add-FakeProcess -State $state -Path $evilPath
        $ticks = [int64]$proc.StartTime.ToUniversalTime().Ticks
        $json = (@'
{"schemaVersion":1,"runId":"crafted","generation":1,"state":"running","services":[{"service":"gateway","pid":PIDVALUE,"exePath":"EVILPATH","startTicks":"TICKSVALUE"}]}
'@).Replace('PIDVALUE', [string]$proc.Id).Replace('EVILPATH', $evilPath.Replace('\', '\\')).Replace('TICKSVALUE', [string]$ticks)
        [System.IO.File]::WriteAllText($ctx.RegistryPath, $json)
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 1 'stop exit'
        Assert-Equal $stop.StoppedCount 0 'stopped 0'
        Assert-Equal $state.StopCalls 0 'legal schema with foreign path must not stop'
        Assert-Equal $proc._Rec.KillCount 0 'evil process not killed'
        Assert-Equal $proc._Rec.HasExited $false 'still live'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal $parsed.Kind 'Ok' 'schema accepted'
        Assert-Equal @($parsed.Record.services).Count 1 'record kept'
        Assert-Equal $parsed.Record.services[0].exePath $evilPath 'foreign path preserved'
    }

    Invoke-Case 'unknown_service_name_does_not_authorize_stop' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $proc = Add-FakeProcess -State $state -Path $ctx.GatewayExe
        $ticks = [int64]$proc.StartTime.ToUniversalTime().Ticks
        $exeJson = $ctx.GatewayExe.Replace('\', '\\')
        $json = (@'
{"schemaVersion":1,"runId":"sshd","generation":1,"state":"running","services":[{"service":"sshd","pid":PIDVALUE,"exePath":"EXEPATH","startTicks":"TICKSVALUE"}]}
'@).Replace('PIDVALUE', [string]$proc.Id).Replace('EXEPATH', $exeJson).Replace('TICKSVALUE', [string]$ticks)
        [System.IO.File]::WriteAllText($ctx.RegistryPath, $json)
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 1 'stop exit'
        Assert-Equal $stop.Kind 'Malformed' 'kind'
        Assert-Equal $stop.StoppedCount 0 'stopped 0'
        Assert-Equal $state.StopCalls 0 'unknown service must not stop'
        Assert-Equal $proc._Rec.KillCount 0 'not killed'
        Assert-True (Test-Path -LiteralPath $ctx.RegistryPath) 'registry kept'
    }

    Invoke-Case 'duplicate_service_does_not_authorize_stop' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $p1 = Add-FakeProcess -State $state -Path $ctx.GatewayExe
        $p2 = Add-FakeProcess -State $state -Path $ctx.GatewayExe
        $t1 = [int64]$p1.StartTime.ToUniversalTime().Ticks
        $t2 = [int64]$p2.StartTime.ToUniversalTime().Ticks
        $exeJson = $ctx.GatewayExe.Replace('\', '\\')
        $json = (@'
{"schemaVersion":1,"runId":"dup","generation":1,"state":"running","services":[{"service":"gateway","pid":PID1,"exePath":"EXEPATH","startTicks":"T1"},{"service":"gateway","pid":PID2,"exePath":"EXEPATH","startTicks":"T2"}]}
'@).Replace('PID1', [string]$p1.Id).Replace('PID2', [string]$p2.Id).Replace('EXEPATH', $exeJson).Replace('T1', [string]$t1).Replace('T2', [string]$t2)
        [System.IO.File]::WriteAllText($ctx.RegistryPath, $json)
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 1 'stop exit'
        Assert-Equal $stop.Kind 'Malformed' 'kind'
        Assert-Equal $state.StopCalls 0 'duplicate service must not stop'
        Assert-Equal $p1._Rec.KillCount 0 'p1 not killed'
        Assert-Equal $p2._Rec.KillCount 0 'p2 not killed'
        Assert-True (Test-Path -LiteralPath $ctx.RegistryPath) 'registry kept'
    }

    Invoke-Case 'unknown_service_start_zero_spawn' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $built = New-StackRunRecord -Context $ctx
        Assert-Equal $built.Ok $true 'generation'
        $one = Start-StackServiceForRun -Context $ctx -RunId $built.Record.runId -Generation $built.Record.generation -ServiceName 'sshd'
        Assert-Equal $one.Ok $false 'unknown service'
        Assert-Equal $state.SpawnCount 0 'no spawn'
        Assert-Equal $state.StopCalls 0 'no kill'
        Assert-True ($one.Message -match 'Unknown service') 'message'
    }

    Invoke-Case 'running_submit_requires_three_starting' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $built = New-StackRunRecord -Context $ctx
        $one = Start-StackServiceForRun -Context $ctx -RunId $built.Record.runId -Generation $built.Record.generation -ServiceName 'gateway'
        Assert-Equal $one.Ok $true 'gateway'
        $threw = $false
        try {
            Set-StackRunRunning -Context $ctx -RunId $built.Record.runId -Generation $built.Record.generation
        } catch {
            $threw = $true
            Assert-True ([string]$_ -match 'unique' -or [string]$_.Exception.Message -match 'unique') 'requires the remaining services'
        }
        Assert-True $threw 'running submit must fail'
        $parsed = Read-TestRegistry $ctx
        Assert-Equal $parsed.Record.state 'starting' 'still starting'
        Assert-Equal @($parsed.Record.services).Count 1 'only gateway'
    }

    Invoke-Case 'stop_order_town_game_gateway' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        Assert-Equal (Start-OwnedStack -Context $ctx).ExitCode 0 'start'
        $stop = Stop-OwnedStack -Context $ctx
        Assert-Equal $stop.ExitCode 0 'stop exit'
        Assert-Equal $state.StopPaths.Count 3 'three stops'
        Assert-True (Test-StackExePathEqual $state.StopPaths[0] $ctx.TownExe) 'first town'
        Assert-True (Test-StackExePathEqual $state.StopPaths[1] $ctx.GameExe) 'second game'
        Assert-True (Test-StackExePathEqual $state.StopPaths[2] $ctx.GatewayExe) 'third gateway'
    }

    Invoke-Case 'failure_cleanup_order_town_game_gateway' {
        $state = New-FakeState
        $ctx = New-TestContext $state
        $state.FailRunningWriteOnce = $true
        $start = Start-OwnedStack -Context $ctx
        Assert-Equal $start.ExitCode 1 'start exit'
        Assert-Equal $state.SpawnCount 3 'all three spawned'
        Assert-Equal $state.StopPaths.Count 3 'three cleanup stops'
        Assert-True (Test-StackExePathEqual $state.StopPaths[0] $ctx.TownExe) 'cleanup first town'
        Assert-True (Test-StackExePathEqual $state.StopPaths[1] $ctx.GameExe) 'cleanup second game'
        Assert-True (Test-StackExePathEqual $state.StopPaths[2] $ctx.GatewayExe) 'cleanup third gateway'
        Assert-Equal $state.WaitLiveCount 0 'no wait on unverified live process'
        Assert-Equal $state.WaitCalls 3 'one bounded wait per stopped service'
        Assert-Equal $state.LastWaitTimeoutMs $ctx.WaitExitTimeoutMs 'stack cleanup uses the configured timeout'
    }

    Invoke-Case 'source_has_no_name_kill_or_taskkill' {
        $serverRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
        $files = @(
            'start-stack.ps1',
            'start-stack-bg.ps1',
            'stop-stack.ps1',
            'run-stack-common.ps1'
        )
        foreach ($rel in $files) {
            $path = Join-Path $serverRoot $rel
            $text = [System.IO.File]::ReadAllText($path)
            Assert-True ($text -notmatch 'taskkill') "$rel contains taskkill"
            Assert-True ($text -notmatch 'pgrep') "$rel contains pgrep"
            Assert-True ($text -notmatch 'Get-Process\s+-Name') "$rel Get-Process -Name"
            Assert-True ($text -notmatch '(?i)\$pid\s*=') "$rel assigns automatic `$PID"
            Assert-True ($text -notmatch 'handshake') "$rel still has handshake"
        }
    }
}
finally {
    Remove-Item -LiteralPath $script:TestRoot -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
Write-Host ("SUMMARY passed={0} failed={1} total={2}" -f $script:Passed, $script:Failed, ($script:Passed + $script:Failed))
foreach ($line in $script:Results) { Write-Host $line }
if ($script:Failed -ne 0) { exit 1 }
exit 0
