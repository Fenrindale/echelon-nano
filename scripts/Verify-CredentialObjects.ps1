. (Join-Path $PSScriptRoot 'Common.ps1')
$project=(& docker compose config --format json|ConvertFrom-Json).name
if($script:ApiBase -ne 'http://127.0.0.1:18432' -or $project -eq 'echelon-nano' -or $project -notmatch '^echelon-nano-.*verification$'){throw 'Use only an isolated verification project on port 18432'}
$script:count=0
function Check-Object([bool]$condition,[string]$message){if(-not $condition){throw $message};$script:count++}
function Deny-Object([scriptblock]$call,[int]$expected=403){$denied=$false;try{$null=&$call}catch{$denied=[int]$_.Exception.Response.StatusCode -eq $expected};Check-Object $denied "Expected HTTP $expected"}
function Domain-Object([string]$task,[string]$tool,$inputData){Invoke-Echelon '/v1/operator/domain' 'POST' @{tenant_id=$tenant;task_id=$task;tool=$tool;input=$inputData}}
function Agent-Object([string]$task,[string]$token,[string]$tool,$inputData){Invoke-Echelon '/v1/tools/invoke' 'POST' @{tenant_id=$tenant;task_id=$task;target='owned:objects';tool=$tool;input=$inputData} $token}
function Token-Object([string]$task,[string]$order){(Invoke-Echelon '/v1/operator/role-tokens' 'POST' @{role='agent';tenant_id=$tenant;task_id=$task;work_order_id=$order;targets=@('owned:objects')}).token}
function Read-ObjectVault([string]$path){
    if($path -notmatch '^usersecrets/[0-9a-f-]{36}$|^usersecrets/objects/[0-9a-f-]{36}$'){throw 'Unexpected owned fixture path'}
    $sealed=Unprotect-RuntimeBytes (Join-Path $script:RuntimeRoot 'vault-recovery.dpapi')
    try{
        $rootToken=([Text.Encoding]::UTF8.GetString($sealed)|ConvertFrom-Json).root_token
        $json=$rootToken|docker compose exec -T vault /bin/sh -ec ('VAULT_TOKEN=$(tr -d "\015\012"); export VAULT_TOKEN; export VAULT_ADDR=http://127.0.0.1:8200; vault kv get -format=json -mount=echelon '+$path)
        if($LASTEXITCODE -ne 0){throw 'Owned fixture Vault read failed'}
        return ($json|ConvertFrom-Json -AsHashtable)['data']
    }finally{$rootToken=$null;$json=$null;[Array]::Clear($sealed,0,$sealed.Length)}
}
$tenant=(Invoke-Echelon '/v1/operator/tenants' 'POST' @{name='Owned independent credential objects'}).id
$source=(Invoke-Echelon '/v1/operator/tasks' 'POST' @{tenant_id=$tenant;tenant_name='Owned credential objects';goal='Import owned credential fixture';contract=@{kind='work';allowed_tools=@('credential.import')}}).task_id
$fixture="JENKINS_USER=owned-user`nJENKINS_TOKEN=owned-identity-token`nJENKINS_URL=http://fixture:8081`nESET_PASSWORD=owned-unrelated-secret`nMCP_TOKEN=owned-mcp-prepare-value`nEMPTY="
$artifact=(Invoke-Echelon '/v1/operator/artifacts' 'POST' @{tenant_id=$tenant;task_id=$source;artifact=@{request_id=[guid]::NewGuid().ToString();name='env.txt';content=$fixture}}).artifact.id
$null=Invoke-Echelon "/v1/operator/tasks/$source" 'PATCH' @{tenant_id=$tenant;contract=@{kind='work';allowed_tools=@('credential.import');input_artifacts=@($artifact)};reason='Owned import only'}
$order=Domain-Object $source 'agent.delegate' @{request_id=[guid]::NewGuid().ToString();target='owned:objects';objective='Import synthetic fields';expected_output='Metadata and storage receipt'}
$importToken=Token-Object $source $order.work_order_id
$imported=Agent-Object $source $importToken 'credential.import' @{artifact_id=$artifact}
Check-Object ($imported.objects.Count -eq 6 -and @($imported.objects.id|Sort-Object -Unique).Count -eq 6) 'Import did not create one stable object per field'
$replayed=Agent-Object $source $importToken 'credential.import' @{artifact_id=$artifact}
Check-Object ($replayed.replayed -and ($replayed.objects.id -join ',') -eq ($imported.objects.id -join ',')) 'Import replay duplicated objects'
$index=Read-ObjectVault ('usersecrets/'+$imported.bundle.id)
Check-Object ($index['data']['format'] -eq 'credential_objects_v1' -and -not $index['data'].ContainsKey('variables')) 'New source collection still contains all secret values'
foreach($object in $imported.objects){
    $stored=Read-ObjectVault ('usersecrets/objects/'+$object.id)
    Check-Object ($stored['metadata']['version'] -eq $object.version -and $stored['data']['variable'] -eq $object.variable -and $stored['data'].ContainsKey('value') -and -not $stored['data'].ContainsKey('variables')) 'Vault field was not independently stored/versioned'
}
$objects=@{};foreach($object in $imported.objects){$objects[$object.variable]=$object}
$selected=@('JENKINS_USER','JENKINS_TOKEN','JENKINS_URL'|ForEach-Object{@{id=$objects[$_].id;version=$objects[$_].version}})
$binding=@{kind='jenkins';base_url='http://fixture:8081';username_variable='JENKINS_USER';token_variable='JENKINS_TOKEN';allow_private=$true;allow_http=$true;source_artifact_id=$artifact;target_variable='JENKINS_URL'}
$task=(Invoke-Echelon '/v1/operator/tasks' 'POST' @{tenant_id=$tenant;tenant_name='Owned credential objects';goal='Verify an existing independent Jenkins identity'}).task_id
$contract=@{kind='work';allowed_tools=@('credential.check');credential_objects=$selected;credential_bindings=@($binding);max_work_orders=0}
$null=Invoke-Echelon "/v1/operator/tasks/$task" 'PATCH' @{tenant_id=$tenant;contract=$contract;reason='Select three exact objects without granting the original file'}
$order=Domain-Object $task 'agent.delegate' @{request_id=[guid]::NewGuid().ToString();target='owned:objects';objective='Verify selected identity';expected_output='Actual authentication receipt'}
$agent=Token-Object $task $order.work_order_id
$view=Agent-Object $task $agent 'credential.inspect' @{object_id=$objects['JENKINS_TOKEN'].id}
Check-Object ($view.object.variable -eq 'JENKINS_TOKEN' -and $view.object.values_withheld -and -not ($view|ConvertTo-Json -Depth 10).Contains('owned-identity-token')) 'Object inspection leaked a value'
Deny-Object {Agent-Object $task $agent 'credential.inspect' @{object_id=$objects['ESET_PASSWORD'].id}} 404
$checked=Agent-Object $task $agent 'credential.check' @{object_id=$objects['JENKINS_TOKEN'].id;binding_index=0}
Check-Object $checked.observation.authenticated 'Object-only contract could not execute the real fixture identity request'
Deny-Object {Agent-Object $task $agent 'credential.check' @{object_id=$objects['ESET_PASSWORD'].id;binding_index=0}}
$bad=@{}+$contract;$bad.credential_objects=@(@{id=$objects['JENKINS_TOKEN'].id;version=2})
Deny-Object {Invoke-Echelon "/v1/operator/tasks/$task" 'PATCH' @{tenant_id=$tenant;contract=$bad;reason='Owned invalid version'}} 400
$revoked=@{}+$contract;$revoked.credential_objects=@($selected|Where-Object{$_.id -ne $objects['JENKINS_TOKEN'].id})
$null=Invoke-Echelon "/v1/operator/tasks/$task" 'PATCH' @{tenant_id=$tenant;contract=$revoked;reason='Owned field revocation'}
Deny-Object {Agent-Object $task $agent 'credential.check' @{object_id=$objects['JENKINS_TOKEN'].id;binding_index=0}}
$foreign=(Invoke-Echelon '/v1/operator/tenants' 'POST' @{name='Owned foreign object tenant'}).id
$foreignTask=(Invoke-Echelon '/v1/operator/tasks' 'POST' @{tenant_id=$foreign;tenant_name='Owned foreign object tenant';goal='Owned foreign object access'}).task_id
Deny-Object {Invoke-Echelon '/v1/operator/domain' 'POST' @{tenant_id=$foreign;task_id=$foreignTask;tool='credential.inspect';input=@{object_id=$objects['JENKINS_TOKEN'].id}}} 404

# Actual MCP authentication uses one selected object; no original bundle is granted.
$mcpTask=(Invoke-Echelon '/v1/operator/tasks' 'POST' @{tenant_id=$tenant;tenant_name='Owned credential objects';goal='Prepare owned MCP http://fixture:8081/mcp and list its synthetic items'}).task_id
$mcpContract=@{kind='work';allowed_tools=@('mcp.call');credential_objects=@();urls=@(@{url='http://fixture:8081/mcp';allow_private=$true;allow_http=$true});max_work_orders=0}
$null=Invoke-Echelon "/v1/operator/tasks/$mcpTask" 'PATCH' @{tenant_id=$tenant;contract=$mcpContract;reason='Owned MCP configuration without credentials'}
$spec=@{transport='http';url='http://fixture:8081/mcp';allow_private=$true;allow_http=$true;environment=@(@{name='MCP_AUTH_TOKEN';object_id=$objects['MCP_TOKEN'].id;version=1})}
Deny-Object {Domain-Object $mcpTask 'mcp.prepare' @{request_id=[guid]::NewGuid().ToString();name='Owned object MCP';reason='Unselected field must not prepare';spec=$spec}}
$mcpContract.credential_objects=@(@{id=$objects['MCP_TOKEN'].id;version=1})
$null=Invoke-Echelon "/v1/operator/tasks/$mcpTask" 'PATCH' @{tenant_id=$tenant;contract=$mcpContract;reason='Select the single MCP token object'}
$ready=Domain-Object $mcpTask 'mcp.prepare' @{request_id=[guid]::NewGuid().ToString();name='Owned object MCP';reason='Actual object-backed initialization';spec=$spec}
Check-Object ($ready.status -eq 'ready') 'Handler could not prepare MCP using a single object'
$mcpContract.mcp_tools=@(@{server_id=$ready.id;version=$ready.version;tools=@('list_items')})
$null=Invoke-Echelon "/v1/operator/tasks/$mcpTask" 'PATCH' @{tenant_id=$tenant;contract=$mcpContract;reason='Pin actual MCP grant'}
$order=Domain-Object $mcpTask 'agent.delegate' @{request_id=[guid]::NewGuid().ToString();target='owned:objects';objective='List fixture items';expected_output='Actual authenticated result'}
$mcpAgent=Token-Object $mcpTask $order.work_order_id
$called=Agent-Object $mcpTask $mcpAgent 'mcp.call' @{request_id=[guid]::NewGuid().ToString();server_id=$ready.id;tool='list_items';arguments=@{}}
Check-Object ($called.operation_ok -and ($called.result.content[0].text|ConvertFrom-Json).authenticated) 'MCP field object did not authenticate'
Check-Object (-not ($called|ConvertTo-Json -Depth 20).Contains('owned-mcp-prepare-value')) 'MCP response leaked the object value'
Check-Object (-not ($called|ConvertTo-Json -Depth 20).Contains('owned-unrelated-secret')) 'Unrelated field reached MCP'
# Seed the exact pre-0024 layout in this disposable project, then exercise actual startup migration.
$legacySource=(Invoke-Echelon '/v1/operator/tasks' 'POST' @{tenant_id=$tenant;tenant_name='Owned credential objects';goal='Owned historical credential fixture';contract=@{kind='work';allowed_tools=@('credential.import')}}).task_id
$legacyText="LEGACY_TOKEN=owned-migration-value`nLEGACY_REGION=fixture-region"
$legacyArtifact=(Invoke-Echelon '/v1/operator/artifacts' 'POST' @{tenant_id=$tenant;task_id=$legacySource;artifact=@{request_id=[guid]::NewGuid().ToString();name='legacy.env';content=$legacyText}}).artifact
$digest=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($legacyArtifact.id+':credential-bundle'))).ToLowerInvariant()
$legacyId=$digest.Substring(0,8)+'-'+$digest.Substring(8,4)+'-'+$digest.Substring(12,4)+'-'+$digest.Substring(16,4)+'-'+$digest.Substring(20,12)
$oldPayload=@{tenant_id=$tenant;source_artifact_id=$legacyArtifact.id;source_sha256=$legacyArtifact.sha256;variables=@{LEGACY_TOKEN='owned-migration-value';LEGACY_REGION='fixture-region'}}
$sealed=Unprotect-RuntimeBytes (Join-Path $script:RuntimeRoot 'vault-recovery.dpapi')
try{
    $rootToken=([Text.Encoding]::UTF8.GetString($sealed)|ConvertFrom-Json).root_token
    $payload=$rootToken+"`n"+($oldPayload|ConvertTo-Json -Depth 8 -Compress)
    $written=$payload|docker compose exec -T vault /bin/sh -ec ('IFS= read -r VAULT_TOKEN; export VAULT_TOKEN; export VAULT_ADDR=http://127.0.0.1:8200; vault kv put -format=json -mount=echelon usersecrets/'+$legacyId+' -')
    if($LASTEXITCODE -ne 0){throw 'Owned legacy fixture write failed'}
}finally{$rootToken=$null;$payload=$null;$written=$null;[Array]::Clear($sealed,0,$sealed.Length)}
$sql="INSERT INTO credential_bundles(id,tenant_id,source_task_id,source_artifact_id,source_sha256,name,entry_names,empty_names,vault_version) VALUES('$legacyId','$tenant','$legacySource','$($legacyArtifact.id)','$($legacyArtifact.sha256)','legacy.env','[""LEGACY_TOKEN"",""LEGACY_REGION""]','[]',1);"
$null=$sql|docker compose exec -T postgres psql -X -qAt -v ON_ERROR_STOP=1 -U echelon -d echelon
if($LASTEXITCODE -ne 0){throw 'Owned historical metadata seed failed'}
function Restart-ObjectFixture{
    Invoke-Compose @('restart','core')|Out-Null
    $ready=$false
    for($attempt=0;$attempt -lt 40;$attempt++){try{$ready=(Invoke-RestMethod "$script:ApiBase/readyz" -TimeoutSec 2).status -eq 'ready'}catch{};if($ready){break};Start-Sleep -Milliseconds 500}
    Check-Object $ready 'Isolated core did not recover after migration/restart'
}
Restart-ObjectFixture
$catalog=Invoke-Echelon "/v1/operator/credentials?tenant_id=$tenant"
$legacyObjects=@($catalog.objects|Where-Object bundle_id -eq $legacyId)
Check-Object ($legacyObjects.Count -eq 2) 'Historical bundle did not become two independent objects'
$archived=Read-ObjectVault ('usersecrets/'+$legacyId)
Check-Object ($archived['metadata']['version'] -eq 1 -and $archived['data']['variables'].Count -eq 2) 'Migration rewrote the historical Vault record'
foreach($object in $legacyObjects){$field=Read-ObjectVault ('usersecrets/objects/'+$object.id);Check-Object ($field['data']['value'] -eq $oldPayload.variables[$object.variable]) 'Migrated field does not match its original value'}
Restart-ObjectFixture
$again=@((Invoke-Echelon "/v1/operator/credentials?tenant_id=$tenant").objects|Where-Object bundle_id -eq $legacyId)
Check-Object (($again.id -join ',') -eq ($legacyObjects.id -join ',')) 'Restart duplicated or replaced migrated identities'
$null=Invoke-Echelon "/v1/operator/tasks/$legacySource" 'PATCH' @{tenant_id=$tenant;contract=@{kind='work';allowed_tools=@('credential.import');input_artifacts=@($legacyArtifact.id)};reason='Owned legacy import replay'}
$order=Domain-Object $legacySource 'agent.delegate' @{request_id=[guid]::NewGuid().ToString();target='owned:objects';objective='Replay imported source';expected_output='Existing immutable identities'}
$legacyAgent=Token-Object $legacySource $order.work_order_id
$legacyReplay=Agent-Object $legacySource $legacyAgent 'credential.import' @{artifact_id=$legacyArtifact.id}
Check-Object ($legacyReplay.replayed -and $legacyReplay.objects.Count -eq 2 -and $legacyReplay.bundle.id -eq $legacyId) 'Legacy import replay did not preserve the original bundle/object identities'
$result=@{passed=$true;assertions=$script:count;objects=6;object_only_identity_verified=$true;object_only_mcp_verified=$true;unrelated_field_denied=$true;version_and_revocation_verified=$true;tenant_isolation_verified=$true;legacy_migration_and_restart_verified=$true;checked_at=[DateTimeOffset]::UtcNow.ToString('o')}
Write-PrivateText (Join-Path $script:RuntimeRoot 'evidence/credential-objects.json') ($result|ConvertTo-Json -Depth 5)
$result|ConvertTo-Json -Compress
