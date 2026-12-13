# Runs as the Windows user who owns this installation's DPAPI material.
. (Join-Path $PSScriptRoot 'Common.ps1')
$configuration = Join-Path $script:RuntimeRoot 'local-autostart.json'
if (-not (Test-Path -LiteralPath $configuration)) { throw 'Local autostart is not installed.' }
$setup = Get-Content -LiteralPath $configuration -Raw | ConvertFrom-Json -AsHashtable
$lease = Enter-LocalMaintenance $script:RuntimeRoot -TryOnly
if (-not $lease) { @{status='maintenance_active'}|ConvertTo-Json -Compress; return }
$previousContext = $env:DOCKER_CONTEXT

function Invoke-StartupDocker {
    param([string[]]$Arguments, [string]$InputText)
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = (Get-Command docker -ErrorAction Stop).Source
    $start.WorkingDirectory = $script:ProjectRoot
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $start
    try {
        $null = $process.Start()
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if ($InputText) { $process.StandardInput.Write($InputText) }
        $process.StandardInput.Close()
        if (-not $process.WaitForExit(20000)) {
            $process.Kill($true)
            throw 'startup_docker_timeout'
        }
        # Provider/CLI error bodies are not retained in logs or Task Scheduler.
        $null = $stderr.GetAwaiter().GetResult()
        return @{code=$process.ExitCode;output=$stdout.GetAwaiter().GetResult().Trim()}
    } finally { $process.Dispose() }
}
function Get-StartupContainer([string]$Service) {
    $reply = Invoke-StartupDocker -Arguments @('ps','-a','--filter',"label=com.docker.compose.project=$($setup['project'])",'--filter',"label=com.docker.compose.service=$Service",'--format','{{.ID}}')
    if ($reply.code -ne 0 -or $reply.output -notmatch '^[a-f0-9]{12}$') { throw 'startup_container_missing_or_ambiguous' }
    $state = Invoke-StartupDocker -Arguments @('inspect','--format','{{json .State}}',$reply.output)
    if ($state.code -ne 0) { throw 'startup_container_unavailable' }
    $value = $state.output|ConvertFrom-Json -AsHashtable
    $value['id'] = $reply.output
    return $value
}
function Test-StartupReady {
    try {
        $health = Invoke-RestMethod "$script:ApiBase/readyz" -TimeoutSec 2
        return $health.status -eq 'ready' -and $health.database -and $health.vault -and $health.worker
    } catch { return $false }
}
function Save-StartupStatus([string]$Status, [bool]$Unsealed=$false, [bool]$Reinitialized=$false, [string]$Reason='') {
    $record = @{status=$Status;reason=$Reason;checked_at=[DateTimeOffset]::UtcNow.ToString('o');vault_unsealed=$Unsealed;core_reinitialized=$Reinitialized;business_runs_automatically_resumed=$false}
    Write-PrivateText (Join-Path $script:RuntimeRoot 'local-autostart-status.json') ($record|ConvertTo-Json)
    $record|ConvertTo-Json -Compress
}
try {
    if ($setup['root'] -ne $script:ProjectRoot -or $setup['project'] -ne 'echelon-nano' -or $setup['user_sid'] -ne [Security.Principal.WindowsIdentity]::GetCurrent().User.Value) { throw 'startup_installation_mismatch' }
    $env:DOCKER_CONTEXT = $setup['context']
    $engine = Invoke-StartupDocker -Arguments @('info','--format','{{.ServerVersion}}')
    if ($engine.code -ne 0) { Save-StartupStatus 'docker_unavailable'; return }
    foreach ($volume in $setup['volumes']) {
        $reply = Invoke-StartupDocker -Arguments @('volume','inspect',$volume['name'],'--format','{{.Name}}|{{.CreatedAt}}|{{index .Labels "com.docker.compose.project"}}')
        $parts = $reply.output.Split('|')
        if ($reply.code -ne 0 -or $parts.Count -ne 3 -or $parts[0] -ne $volume['name'] -or $parts[2] -ne $setup['project'] -or ([DateTimeOffset]$parts[1]).UtcTicks -ne $volume['created_at_utc_ticks']) { throw 'startup_volume_identity_changed' }
    }
    if (Test-StartupReady) { Save-StartupStatus 'ready'; return }
    foreach ($path in @('operator.dpapi','vault-recovery.dpapi','bootstrap/postgres-password','bootstrap/worker-token')) {
        if (-not (Test-Path -LiteralPath (Join-Path $script:RuntimeRoot $path))) { throw 'startup_recovery_material_missing' }
    }
    $vault = Get-StartupContainer 'vault'
    $core = Get-StartupContainer 'core'
    # Docker's unless-stopped policy honors an intentionally stopped installation.
    if (-not $vault['Running']) { Save-StartupStatus 'stopped'; return }
    $reply = Invoke-StartupDocker -Arguments @('compose','exec','-T','vault','/bin/sh','-ec','export VAULT_ADDR=http://127.0.0.1:8200; vault status -format=json')
    if ($reply.code -notin @(0,2)) { throw 'startup_vault_unavailable' }
    $seal = $reply.output|ConvertFrom-Json -AsHashtable
    if (-not $seal['initialized']) { throw 'startup_refuses_new_vault' }
    if (-not $seal['sealed'] -and -not $core['Running'] -and $core['ExitCode'] -eq 0) { Save-StartupStatus 'stopped'; return }
    $unsealed = $false
    if ($seal['sealed']) {
        $bytes = $null; $recovery = $null; $payload = $null
        try {
            $bytes = Unprotect-RuntimeBytes (Join-Path $script:RuntimeRoot 'vault-recovery.dpapi')
            $recovery = [Text.Encoding]::UTF8.GetString($bytes)|ConvertFrom-Json -AsHashtable
            $payload = @{key=$recovery['keys_base64'][0]}|ConvertTo-Json -Compress
            # The key goes through stdin, never command arguments, mounts or logs.
            $reply = Invoke-StartupDocker -Arguments @('compose','exec','-T','vault','/bin/sh','-ec','export VAULT_ADDR=http://127.0.0.1:8200; vault write -format=json sys/unseal -') -InputText $payload
            if ($reply.code -ne 0) { throw 'startup_vault_unseal_failed' }
            $unsealed = $true
        } finally {
            if ($bytes) { [Array]::Clear($bytes,0,$bytes.Length) }
            $recovery=$null; $payload=$null
        }
    }
    for ($attempt=0; $attempt -lt 10; $attempt++) {
        if (Test-StartupReady) { Save-StartupStatus 'ready' $unsealed; return }
        Start-Sleep -Seconds 1
    }
    $core = Get-StartupContainer 'core'
    if ($core['Running'] -and -not $core['Restarting']) { Save-StartupStatus 'running_core_preserved' $unsealed; return }
    if (-not $core['Running'] -and $core['ExitCode'] -eq 0) { Save-StartupStatus 'stopped' $unsealed; return }
    $scopedToken = $null
    try {
        $scopedToken = [IO.File]::ReadAllText((Join-Path $script:RuntimeRoot 'bootstrap/vault-core-token')).Trim()
        $probe = Invoke-StartupDocker -Arguments @('compose','exec','-T','vault','/bin/sh','-ec','IFS= read -r VAULT_TOKEN; export VAULT_TOKEN; export VAULT_ADDR=http://127.0.0.1:8200; vault kv get -format=json -mount=echelon runtime/identity >/dev/null') -InputText ($scopedToken+"`n")
    } finally { $scopedToken = $null }
    if ($probe.code -eq 0) {
        $restart = Invoke-StartupDocker -Arguments @('restart',$core['id'])
        if ($restart.code -ne 0) { throw 'startup_core_restart_failed' }
        for ($attempt=0; $attempt -lt 10; $attempt++) {
            if (Test-StartupReady) { Save-StartupStatus 'ready' $unsealed; return }
            Start-Sleep -Seconds 1
        }
        throw 'startup_core_not_ready'
    }
    # Never build/pull or replace a missing installation during automatic recovery.
    foreach ($image in $setup['images']) {
        $reply = Invoke-StartupDocker -Arguments @('image','inspect',$image,'--format','{{.Id}}')
        if ($reply.code -ne 0) { throw 'startup_local_image_missing' }
    }
    $null = & (Join-Path $PSScriptRoot 'Initialize-Local.ps1') -SkipBuild 2>&1
    if (-not (Test-StartupReady)) { throw 'startup_readiness_failed' }
    Save-StartupStatus 'ready' $unsealed $true
} catch {
    $reason = if ($_.Exception.Message -match '^startup_[a-z_]+$') { $_.Exception.Message } else { 'startup_operation_failed' }
    Save-StartupStatus 'recovery_failed' -Reason $reason
    throw 'Automatic Echelon startup failed; inspect the installation and protected recovery material.'
} finally {
    $env:DOCKER_CONTEXT = $previousContext
    Exit-LocalMaintenance $lease
}
