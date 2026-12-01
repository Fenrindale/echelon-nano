. (Join-Path $PSScriptRoot 'Common.ps1')
$project=(& docker compose config --format json|ConvertFrom-Json).name
if($script:ApiBase -ne 'http://127.0.0.1:18432' -or $project -notmatch '^echelon-nano-.*verification$'){throw 'Use only the isolated port-18432 verification copy'}
$count=0
function Check-Registration([bool]$ok,[string]$message){if(-not $ok){throw $message};$script:count++}
function Sql-Registration([string]$sql){$out=@($sql|docker compose exec -T postgres psql -X -qAt -v ON_ERROR_STOP=1 -U echelon -d echelon);if($LASTEXITCODE -ne 0){throw 'Owned OAuth fixture SQL failed'};return $out}
function Deny-Registration([scriptblock]$call,[int]$status=400){$denied=$false;try{$null=&$call}catch{$denied=[int]$_.Exception.Response.StatusCode -eq $status};Check-Registration $denied "Expected HTTP $status"}
function Query-Registration($attempt){$q=@{};foreach($pair in ([uri]$attempt.authorize_url).Query.TrimStart('?').Split('&')){$p=$pair.Split('=',2);$q[$p[0]]=[uri]::UnescapeDataString($p[1])};return $q}
function Seed-Registration([string]$label){
    $subject='owned-subject-'+$label;$client='owned-client-'+$label
    $id=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes("https://auth.openai.com|$subject|$client"))).ToLowerInvariant()
    $record=@{issuer='https://auth.openai.com';subject=$subject;client_id=$client;host_id='owned-registration-host';access_token='owned-access';refresh_token='owned-refresh';id_token='owned-id';scopes=@('chatgpt.tokens.use.direct');expires_at=[DateTimeOffset]::UtcNow.AddHours(1).ToUnixTimeSeconds();generation=3}
    $token=Get-Content (Join-Path $script:RuntimeRoot 'bootstrap/vault-core-token') -Raw
    try{
        $null=($token.Trim()+"`n"+($record|ConvertTo-Json -Compress))|docker compose exec -T vault /bin/sh -ec ('IFS= read -r VAULT_TOKEN; export VAULT_TOKEN; export VAULT_ADDR=http://127.0.0.1:8200; vault kv put -format=json -mount=echelon oauth/'+$id+' -')
        if($LASTEXITCODE -ne 0){throw 'Owned OAuth fixture Vault write failed'}
    }finally{$token=$null}
    $null=Sql-Registration "INSERT INTO oauth_connections(id,credential_version,generation,expires_at,plan_enabled) VALUES('$id',1,3,$($record.expires_at),true);"
    return $id
}
$initial=@((Invoke-Echelon '/v1/auth/connections').connections)
Check-Registration ($initial.Count -eq 0) 'OAuth verification requires a fresh isolated account database'
$first=Seed-Registration ('first-'+[guid]::NewGuid().ToString('N'))
$before=Sql-Registration 'SELECT count(*) FROM oauth_connections;'
$a=Invoke-Echelon '/v1/auth/start' 'POST' @{};$q=Query-Registration $a
Check-Registration ($q.client_id -like 'owned-client-first-*' -and -not $q.ContainsKey('agent_name_hint')) 'Default returning login created a new registration'
$b=Invoke-Echelon '/v1/auth/start' 'POST' @{};$next=Query-Registration $b
Check-Registration ($q.client_id -eq $next.client_id -and $q.ext_agent_host_id -eq $next.ext_agent_host_id) 'Returning login changed the client/host mapping'
Check-Registration ($q.state -ne $next.state -and $q.nonce -ne $next.nonce -and $q.code_challenge -ne $next.code_challenge) 'Returning login reused anti-replay state'
Check-Registration ((Sql-Registration 'SELECT count(*) FROM oauth_connections;')[0] -eq $before[0]) 'Starting a returning login inserted a connection'
$second=Seed-Registration ('second-'+[guid]::NewGuid().ToString('N'))
Deny-Registration {Invoke-Echelon '/v1/auth/start' 'POST' @{}}
$selected=Query-Registration (Invoke-Echelon '/v1/auth/start' 'POST' @{connection_id=$second})
Check-Registration ($selected.client_id -like 'owned-client-second-*') 'Explicit account selection used another registration'
$fresh=Query-Registration (Invoke-Echelon '/v1/auth/start' 'POST' @{new_account=$true})
Check-Registration ($fresh.client_id -eq 'dynamic_agent_client' -and $fresh.ContainsKey('agent_name_hint')) 'Explicit new-account registration failed'
Deny-Registration {Invoke-Echelon '/v1/auth/start' 'POST' @{new_account=$true;connection_id=$first}}
$tenant=(Invoke-Echelon '/v1/operator/tenants' 'POST' @{name='Owned OAuth registration'}).id
$task=(Invoke-Echelon '/v1/operator/tasks' 'POST' @{tenant_id=$tenant;tenant_name='Owned OAuth registration';goal='Owned active-account guard';contract=@{kind='work';allowed_tools=@()}}).task_id
$run=[guid]::NewGuid().ToString()
$null=Sql-Registration "INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES('$run','$tenant','$task','$run','{`"connection_id`":`"$first`"}','{}','running');"
Deny-Registration {Invoke-Echelon "/v1/auth/connections/$first/archive" 'POST' @{}}
$null=Sql-Registration "UPDATE execution_runs SET status='paused' WHERE id='$run';"
$archive=Invoke-Echelon "/v1/auth/connections/$first/archive" 'POST' @{}
Check-Registration ($archive.status -eq 'archived' -and $archive.history_preserved) 'Deactivation did not preserve the original registration'
$null=Invoke-Echelon "/v1/auth/connections/$first/archive" 'POST' @{}
$rows=@((Invoke-Echelon '/v1/auth/connections').connections)
Check-Registration ($rows.Count -eq 1 -and $rows[0].id -eq $second) 'Inactive registration remains in the active picker'
Deny-Registration {Invoke-Echelon "/v1/auth/connections/$first/models"}
Deny-Registration {Invoke-Echelon "/v1/auth/connections/$first/refresh" 'POST' @{expected_generation=3}}
Check-Registration ((Sql-Registration "SELECT count(*) FROM audit_records WHERE action='oauth.archive' AND details->>'connection_id'='$first';")[0] -eq '1') 'Deactivation replay duplicated the audit record'
Check-Registration ((Sql-Registration 'SELECT count(*) FROM oauth_connections;')[0] -eq '2') 'Deactivation deleted historical registration metadata'
$result=@{passed=$true;assertions=$count;returning_registration_reused=$true;fresh_anti_replay_parameters=$true;explicit_new_account_only=$true;inactive_registration_blocked=$true;history_preserved=$true;external_oauth_requests=0;checked_at=[DateTimeOffset]::UtcNow.ToString('o')}
Write-PrivateText (Join-Path $script:RuntimeRoot 'evidence/oauth-registration.json') ($result|ConvertTo-Json -Depth 4)
$result|ConvertTo-Json -Compress
