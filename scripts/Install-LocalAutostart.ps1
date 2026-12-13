param([switch]$Remove)
. (Join-Path $PSScriptRoot 'Common.ps1')
$taskName = 'Echelon Nano - Autostart'
$taskPath = '\Echelon Nano\'
if ($Remove) {
    Unregister-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Confirm:$false
    @{status='removed';task_name=$taskName}|ConvertTo-Json -Compress
    return
}
Initialize-PrivateDirectory $script:RuntimeRoot
$lease = Enter-LocalMaintenance $script:RuntimeRoot
Push-Location $script:ProjectRoot
try {
    $config = (& docker compose config --format json|ConvertFrom-Json -AsHashtable)
    if ($LASTEXITCODE -ne 0 -or $config['name'] -ne 'echelon-nano') { throw 'Install autostart only for the working echelon-nano project.' }
    foreach ($path in @('operator.dpapi','vault-recovery.dpapi','bootstrap/postgres-password','bootstrap/worker-token')) {
        if (-not (Test-Path -LiteralPath (Join-Path $script:RuntimeRoot $path))) { throw 'Initialize this installation before enabling autostart.' }
    }
    $volumes = @()
    foreach ($name in @('echelon-nano_postgres-data','echelon-nano_vault-data','echelon-nano_mcp-packages')) {
        $v = @(& docker volume inspect $name|ConvertFrom-Json -AsHashtable)[0]
        if ($LASTEXITCODE -ne 0 -or $v['Labels']['com.docker.compose.project'] -ne 'echelon-nano') { throw 'Unexpected persistent volume owner.' }
        $volumes += @{name=$name;created_at_utc_ticks=([DateTimeOffset]$v['CreatedAt']).UtcTicks}
    }
    $context = (& docker context show|Out-String).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'Docker context is unavailable.' }
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $setup = @{root=$script:ProjectRoot;project='echelon-nano';context=$context;user_sid=$identity.User.Value;volumes=$volumes;images=@('echelon-nano:local','echelon-nano-worker:local','echelon-nano-mcp:local','hashicorp/vault:1.20.4','postgres:16-alpine')}
    Write-PrivateText (Join-Path $script:RuntimeRoot 'local-autostart.json') ($setup|ConvertTo-Json -Depth 6)
    $program = (Get-Command pwsh -ErrorAction Stop).Source
    $arguments = '-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -File "'+(Join-Path $PSScriptRoot 'Ensure-LocalStarted.ps1')+'"'
    $action = New-ScheduledTaskAction -Execute $program -Argument $arguments -WorkingDirectory $script:ProjectRoot
    $triggers = @((New-ScheduledTaskTrigger -AtLogOn -User $identity.Name),(New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(1) -RepetitionInterval (New-TimeSpan -Minutes 1)))
    $principal = New-ScheduledTaskPrincipal -UserId $identity.Name -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -StartWhenAvailable -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 5)
    $null = Register-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Action $action -Trigger $triggers -Principal $principal -Settings $settings -Description 'Recover only this Echelon installation after Docker restarts, using the current user DPAPI store; do not resume business jobs.' -Force
    @{status='installed';task_name=$taskName;interval_seconds=60;logon_type='Interactive';credentials_in_arguments=$false}|ConvertTo-Json -Compress
} finally { Pop-Location; Exit-LocalMaintenance $lease }
