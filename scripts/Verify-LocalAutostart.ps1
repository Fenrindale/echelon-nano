param([switch]$RestartProject)
. (Join-Path $PSScriptRoot 'Common.ps1')
$taskName='Echelon Nano - Autostart'; $taskPath='\Echelon Nano\'
$count=0
function Assert-Startup([bool]$Ok,[string]$Message){if(-not $Ok){throw $Message};$script:count++}
function Query-Startup([string]$Sql){$rows=@($Sql|docker compose exec -T postgres psql -X -qAt -v ON_ERROR_STOP=1 -U echelon -d echelon);if($LASTEXITCODE -ne 0){throw 'Startup verification database query failed'};return $rows}
function Snapshot-Startup {
    $tables=@('tasks','work_orders','work_order_results','observations','artifacts','knowledge_items','knowledge_revisions','knowledge_submissions','knowledge_tags','knowledge_edges','context_requests','context_packs','context_pack_refs','execution_runs','execution_events','knowledge_ingestion_jobs','knowledge_ingestion_units','knowledge_retention_jobs','credential_objects','mcp_servers','mcp_server_revisions','mcp_call_receipts','tool_receipts')
    $sql=($tables|ForEach-Object{"SELECT jsonb_build_object('table','$_','count',count(*),'hash',md5(string_agg(md5(to_jsonb(t)::text),'' ORDER BY md5(to_jsonb(t)::text)))) FROM $_ t;"}) -join "`n"
    return @(Query-Startup $sql|ForEach-Object{$_|ConvertFrom-Json -AsHashtable})
}
function Wait-Startup {
    $deadline=[DateTimeOffset]::UtcNow.AddMinutes(4)
    do {
        try{$r=Invoke-RestMethod "$script:ApiBase/readyz" -TimeoutSec 2;if($r.status -eq 'ready' -and $r.database -and $r.vault -and $r.worker){return}}catch{}
        if([DateTimeOffset]::UtcNow -gt $deadline){throw 'Scheduled automatic recovery did not become ready'}
        Start-Sleep -Seconds 2
    }while($true)
}
foreach($path in @('Common.ps1','Initialize-Local.ps1','Backup-Local.ps1','Install-LocalAutostart.ps1','Ensure-LocalStarted.ps1','LocalMaintenance.psm1')){
    $errors=$null;$tokens=$null
    $null=[Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot $path),[ref]$tokens,[ref]$errors)
    Assert-Startup ($errors.Count -eq 0) "PowerShell parsing failed: $path"
}
$scheduled=Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName
Assert-Startup ($scheduled.Principal.LogonType -eq 'Interactive') 'Autostart is not bound to the logged-in DPAPI user'
Assert-Startup ($scheduled.Settings.MultipleInstances -eq 'IgnoreNew') 'Scheduled recovery instances can overlap'
Assert-Startup ($scheduled.Actions[0].Arguments.Contains('-WindowStyle Hidden')) 'Autostart opens an interactive window'
$configuration=Join-Path $script:RuntimeRoot 'local-autostart.json'
$original=Get-Content -LiteralPath $configuration -Raw
$setup=$original|ConvertFrom-Json -AsHashtable
Assert-Startup ($setup['project'] -eq 'echelon-nano') 'Wrong autostart installation'
$response=& pwsh -NoLogo -NoProfile -NonInteractive -File (Join-Path $PSScriptRoot 'Ensure-LocalStarted.ps1')
Assert-Startup (($response|ConvertFrom-Json).status -eq 'ready') 'Healthy installation was rejected'
$child=Join-Path $script:RuntimeRoot 'startup-lock-child.ps1'
Write-PrivateText $child @'
param([string]$Common)
. $Common
$lease=Enter-LocalMaintenance $script:RuntimeRoot -TryOnly
if($lease){Exit-LocalMaintenance $lease;exit 8}
'@
$lease=Enter-LocalMaintenance $script:RuntimeRoot
try {
    $nested=Enter-LocalMaintenance $script:RuntimeRoot
    Exit-LocalMaintenance $nested
    & pwsh -NoLogo -NoProfile -NonInteractive -File $child -Common (Join-Path $PSScriptRoot 'Common.ps1')
    Assert-Startup ($LASTEXITCODE -eq 0) 'Another process entered active maintenance'
    $response=& pwsh -NoLogo -NoProfile -NonInteractive -File (Join-Path $PSScriptRoot 'Ensure-LocalStarted.ps1')
    Assert-Startup (($response|ConvertFrom-Json).status -eq 'maintenance_active') 'Autostart ignored the backup/initialization lock'
} finally { Exit-LocalMaintenance $lease; Remove-Item -LiteralPath $child }
$null=Disable-ScheduledTask -TaskPath $taskPath -TaskName $taskName
try {
    $changed=$original|ConvertFrom-Json -AsHashtable
    $changed['volumes'][0]['created_at_utc_ticks']=-1
    Write-PrivateText $configuration ($changed|ConvertTo-Json -Depth 6)
    $null=& pwsh -NoLogo -NoProfile -NonInteractive -File (Join-Path $PSScriptRoot 'Ensure-LocalStarted.ps1') 2>&1
    Assert-Startup ($LASTEXITCODE -ne 0) 'Autostart accepted a replaced data volume'
    $state=Get-Content (Join-Path $script:RuntimeRoot 'local-autostart-status.json') -Raw|ConvertFrom-Json
    Assert-Startup ($state.reason -eq 'startup_volume_identity_changed') 'Volume identity guard did not fail before recovery'
    $changed=$original|ConvertFrom-Json -AsHashtable
    $changed['context']='echelon-owned-nonexistent-startup-context'
    Write-PrivateText $configuration ($changed|ConvertTo-Json -Depth 6)
    $response=& pwsh -NoLogo -NoProfile -NonInteractive -File (Join-Path $PSScriptRoot 'Ensure-LocalStarted.ps1')
    Assert-Startup (($response|ConvertFrom-Json).status -eq 'docker_unavailable') 'Absent Docker engine/context was not deferred'
} finally { Write-PrivateText $configuration $original; $null=Enable-ScheduledTask -TaskPath $taskPath -TaskName $taskName }
if(-not $RestartProject){@{passed=$true;assertions=$count;restart_verified=$false}|ConvertTo-Json -Compress;return}
$active=@(Query-Startup "SELECT (SELECT count(*) FROM execution_runs WHERE status IN ('queued','running'))+(SELECT count(*) FROM knowledge_ingestion_jobs WHERE status IN ('queued','running'))+(SELECT count(*) FROM knowledge_retention_jobs WHERE status IN ('queued','running'));")[0]
Assert-Startup ($active -eq '0') 'Pause active business work before restart verification'
$before=Snapshot-Startup
$otherBefore=@(docker ps -a --format '{{.ID}}|{{.Names}}|{{.State}}|{{.Image}}'|Where-Object{$_ -notmatch '\|echelon-nano-'})
$worker=(docker compose ps -q worker|Out-String).Trim();$mcp=(docker compose ps -q mcp-host|Out-String).Trim()
$null=Disable-ScheduledTask -TaskPath $taskPath -TaskName $taskName
try{
    $ids=@(docker compose ps -q core postgres vault worker mcp-host)
    Assert-Startup ($ids.Count -eq 5) 'Working service inventory is incomplete'
    docker stop $ids|Out-Null
    if($LASTEXITCODE -ne 0){throw 'Owned container stop failed'}
    docker start $ids|Out-Null
    if($LASTEXITCODE -ne 0){throw 'Owned container start failed'}
    Start-Sleep -Seconds 3
    $seal=docker compose exec -T vault /bin/sh -ec 'export VAULT_ADDR=http://127.0.0.1:8200; vault status -format=json'
    Assert-Startup (($seal|ConvertFrom-Json).sealed) 'Cold restart did not reproduce a sealed Vault'
}finally{$null=Enable-ScheduledTask -TaskPath $taskPath -TaskName $taskName}
# Let the actual minute trigger recover the stack; do not call the recovery command.
Wait-Startup
$after=Snapshot-Startup
foreach($old in $before){$now=@($after|Where-Object{$_['table'] -eq $old['table']})[0];Assert-Startup ($now['count'] -eq $old['count'] -and $now['hash'] -eq $old['hash']) ('Business record changed during startup: '+$old['table'])}
Assert-Startup ((docker compose ps -q worker|Out-String).Trim() -eq $worker) 'Automatic recovery recreated Worker'
Assert-Startup ((docker compose ps -q mcp-host|Out-String).Trim() -eq $mcp) 'Automatic recovery recreated MCP host'
$started=(docker inspect (docker compose ps -q core) --format '{{.State.StartedAt}}'|Out-String).Trim()
$null=Start-ScheduledTask -TaskPath $taskPath -TaskName $taskName
Start-Sleep -Seconds 5
Wait-Startup
Assert-Startup ((docker inspect (docker compose ps -q core) --format '{{.State.StartedAt}}'|Out-String).Trim() -eq $started) 'Healthy heartbeat restarted Core'
$tokenFile=Join-Path $script:RuntimeRoot 'bootstrap/vault-core-token'
$originalToken=[IO.File]::ReadAllBytes($tokenFile)
$recovered=$false
try{
    $null=Disable-ScheduledTask -TaskPath $taskPath -TaskName $taskName
    try{
        Write-PrivateText $tokenFile 'owned-expired-startup-credential'
        Invoke-Compose @('up','-d','--no-deps','--force-recreate','core')
    }finally{$null=Enable-ScheduledTask -TaskPath $taskPath -TaskName $taskName}
    Wait-Startup
    $recovered=$true
    for($attempt=0;$attempt -lt 20;$attempt++){
        $state=Get-Content (Join-Path $script:RuntimeRoot 'local-autostart-status.json') -Raw|ConvertFrom-Json
        if($state.core_reinitialized){break};Start-Sleep -Seconds 1
    }
    Assert-Startup $state.core_reinitialized 'Expired application credential did not use protected initialization'
}finally{
    if(-not $recovered){[IO.File]::WriteAllBytes($tokenFile,$originalToken);Invoke-Compose @('up','-d','--no-deps','--force-recreate','core')}
    [Array]::Clear($originalToken,0,$originalToken.Length)
}
Assert-Startup (-not (Test-Path .runtime/bootstrap/vault-recovery.json) -and -not (Test-Path .runtime/bootstrap/operator-input)) 'Recovery plaintext remained on disk'
$final=Snapshot-Startup
foreach($old in $before){$now=@($final|Where-Object{$_['table'] -eq $old['table']})[0];Assert-Startup ($now['count'] -eq $old['count'] -and $now['hash'] -eq $old['hash']) ('Business record changed during credential repair: '+$old['table'])}
$otherAfter=@(docker ps -a --format '{{.ID}}|{{.Names}}|{{.State}}|{{.Image}}'|Where-Object{$_ -notmatch '\|echelon-nano-'})
Assert-Startup (@(Compare-Object $otherBefore $otherAfter).Count -eq 0) 'Another project container changed'
$result=@{passed=$true;assertions=$count;scheduled_cold_start_verified=$true;expired_application_credential_repaired=$true;maintenance_exclusion_verified=$true;business_tables_unchanged=$before.Count;other_projects_untouched=$true;automatic_business_resume=$false;verified_at=[DateTimeOffset]::UtcNow.ToString('o')}
Write-PrivateText (Join-Path $script:RuntimeRoot ('evidence/local-autostart-'+[DateTimeOffset]::UtcNow.ToString('yyyyMMddTHHmmssfff')+'.json')) ($result|ConvertTo-Json -Depth 5)
$result|ConvertTo-Json -Compress
