//! Independently addressable secret fields. Import collections are provenance, never runtime reads.
use crate::{
    error::{AppError, AppResult},
    server::AppState,
    workspace::{self, bad, db, missing},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub id: Uuid,
    pub version: i64,
}
#[derive(Serialize, Deserialize, PartialEq)]
struct Field {
    tenant_id: Uuid,
    bundle_id: Uuid,
    variable: String,
    source_sha256: String,
    value: String,
}
pub fn object_id(bundle: Uuid, variable: &str) -> Uuid {
    workspace::effect_key(bundle, &format!("credential-object:{variable}"))
}
fn namespace(name: &str) -> String {
    let parts: Vec<_> = name.split('_').collect();
    if let Some(i) = parts.iter().position(|p| {
        [
            "AWS",
            "GITLAB",
            "JENKINS",
            "DATABRICKS",
            "ESET",
            "GRAPH",
            "VERACODE",
            "FORTIGATE",
            "ITSM",
            "DB",
            "SSH",
            "SMTP",
            "POP3",
        ]
        .contains(p)
    }) {
        return parts[..=i].join("_");
    }
    for suffix in [
        "_SECRET_ACCESS_KEY",
        "_ACCESS_KEY_ID",
        "_ACCESS_KEY",
        "_SECRET_KEY",
        "_DEFAULT_REGION",
        "_API_TOKEN",
        "_CLIENT_SECRET",
        "_CLIENT_ID",
        "_TENANT_ID",
        "_BASE_URL",
        "_API_KEY",
        "_API_ID",
        "_PASSWORD",
        "_USERNAME",
        "_USER",
        "_TOKEN",
        "_URL",
        "_HOST",
        "_PORT",
        "_MODE",
        "_REGION",
        "_PASS",
    ] {
        if let Some(prefix) = name.strip_suffix(suffix).filter(|p| !p.is_empty()) {
            return prefix.to_string();
        }
    }
    name.to_string()
}
/// A new collection stores only references; an old whole-file record becomes an unused archive.
pub async fn store_index(
    s: &AppState,
    tenant: Uuid,
    bundle: Uuid,
    artifact: Uuid,
    sha: &str,
    entries: &BTreeMap<String, String>,
    existing: bool,
) -> AppResult<u64> {
    let index = json!({"format":"credential_objects_v1","tenant_id":tenant,"source_artifact_id":artifact,"source_sha256":sha,
        "objects":entries.keys().map(|name|json!({"id":object_id(bundle,name),"variable":name})).collect::<Vec<_>>()});
    let path = format!("usersecrets/{bundle}");
    match s.vault.get::<Value>(&path).await? {
        Some(record) if record.value == index => Ok(record.version),
        Some(record)
            if existing
                && record.value["tenant_id"] == json!(tenant)
                && record.value["source_artifact_id"] == json!(artifact)
                && record.value["source_sha256"] == sha
                && record.value["variables"] == json!(entries) =>
        {
            Ok(record.version)
        }
        Some(_) => Err(AppError::bad("credential_version_unconfirmed")),
        None if existing => Err(AppError::bad("credential_vault_record_missing")),
        None => {
            let version = s.vault.put(&path, &index, 0).await?;
            let proof = s.vault.get::<Value>(&path).await?.ok_or_else(missing)?;
            if proof.version != version || proof.value != index {
                return Err(AppError::bad("credential_roundtrip_failed"));
            }
            Ok(version)
        }
    }
}
pub async fn materialize(
    s: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    tenant: Uuid,
    bundle: Uuid,
    sha: &str,
    entries: &BTreeMap<String, String>,
    legacy_archive: bool,
) -> AppResult<()> {
    let targets = crate::credentials::targets(entries);
    for (variable, value) in entries {
        let id = object_id(bundle, variable);
        let path = format!("usersecrets/objects/{id}");
        let expected = Field {
            tenant_id: tenant,
            bundle_id: bundle,
            variable: variable.clone(),
            source_sha256: sha.into(),
            value: value.clone(),
        };
        let version = match s.vault.get::<Field>(&path).await? {
            Some(record) if record.value == expected => record.version,
            Some(_) => return Err(AppError::bad("credential_object_version_unconfirmed")),
            None => s.vault.put(&path, &expected, 0).await?,
        };
        let proof = s.vault.get::<Field>(&path).await?.ok_or_else(missing)?;
        if proof.version != version || proof.value != expected {
            return Err(AppError::bad("credential_object_roundtrip_failed"));
        }
        let target = targets
            .iter()
            .find(|t| t["target_variable"] == variable.as_str())
            .and_then(|t| t["base_url"].as_str());
        sqlx::query("INSERT INTO credential_objects(id,tenant_id,bundle_id,variable,namespace,is_secret,is_empty,vault_version,target_url) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT (tenant_id,bundle_id,variable) DO NOTHING")
            .bind(id).bind(tenant).bind(bundle).bind(variable).bind(namespace(variable)).bind(crate::credentials::secret_name(variable)).bind(value.is_empty()).bind(version as i64)
            .bind(target).execute(&mut **tx).await.map_err(db)?;
        let stored: i64 = sqlx::query_scalar(
            "SELECT vault_version FROM credential_objects WHERE tenant_id=$1 AND id=$2",
        )
        .bind(tenant)
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
        if stored != version as i64 {
            return Err(AppError::bad("credential_object_version_unconfirmed"));
        }
    }
    sqlx::query("INSERT INTO credential_object_layouts(tenant_id,bundle_id,object_count,legacy_vault_archive) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
        .bind(tenant).bind(bundle).bind(entries.len() as i32).bind(legacy_archive).execute(&mut **tx).await.map_err(db)?;
    Ok(())
}
pub async fn migrate_legacy(s: &AppState) -> AppResult<()> {
    let rows=sqlx::query("SELECT b.*,a.body FROM credential_bundles b JOIN artifacts a ON a.tenant_id=b.tenant_id AND a.id=b.source_artifact_id LEFT JOIN credential_object_layouts l ON l.tenant_id=b.tenant_id AND l.bundle_id=b.id WHERE l.bundle_id IS NULL ORDER BY b.id")
        .fetch_all(&s.pool).await.map_err(db)?;
    for row in rows {
        let tenant: Uuid = row.get("tenant_id");
        let bundle: Uuid = row.get("id");
        let bytes: Vec<u8> = row.get("body");
        let sha: String = row.get("source_sha256");
        if workspace::digest(&bytes) != sha {
            return Err(AppError::bad("credential_version_unconfirmed"));
        }
        let entries = crate::credentials::parse(std::str::from_utf8(&bytes).map_err(|_| bad())?)?;
        let mut tx = s.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!("credential-import:{tenant}:{bundle}"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let done:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM credential_object_layouts WHERE tenant_id=$1 AND bundle_id=$2)").bind(tenant).bind(bundle).fetch_one(&mut *tx).await.map_err(db)?;
        if done {
            continue;
        }
        let version = store_index(
            s,
            tenant,
            bundle,
            row.get("source_artifact_id"),
            &sha,
            &entries,
            true,
        )
        .await?;
        if version as i64 != row.get::<i64, _>("vault_version") {
            return Err(AppError::bad("credential_version_unconfirmed"));
        }
        materialize(s, &mut tx, tenant, bundle, &sha, &entries, true).await?;
        sqlx::query("INSERT INTO audit_records(tenant_id,task_id,actor_role,action,outcome,details) VALUES($1,$2,'system','credential.objects_migrated','success',$3)")
            .bind(tenant).bind(row.get::<Uuid,_>("source_task_id")).bind(json!({"bundle_id":bundle,"object_count":entries.len(),"source_and_history_preserved":true,"legacy_vault_archive":true})).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
    }
    Ok(())
}
pub async fn metadata(pool: &PgPool, tenant: Uuid, id: Uuid) -> AppResult<Value> {
    sqlx::query_scalar("SELECT jsonb_build_object('id',o.id,'version',o.vault_version,'variable',o.variable,'namespace',o.namespace,'is_secret',o.is_secret,'is_empty',o.is_empty,'target_url',o.target_url,'bundle_id',b.id,'source_name',b.name,'source_artifact_id',b.source_artifact_id,'source_task_id',b.source_task_id,'source_sha256',b.source_sha256,'values_withheld',true,'storage_layout','independent_object') FROM credential_objects o JOIN credential_bundles b ON b.tenant_id=o.tenant_id AND b.id=o.bundle_id JOIN tasks t ON t.tenant_id=b.tenant_id AND t.id=b.source_task_id WHERE o.tenant_id=$1 AND o.id=$2 AND COALESCE(t.contract->>'model_access','')<>'blocked'")
        .bind(tenant).bind(id).fetch_optional(pool).await.map_err(db)?.ok_or_else(missing)
}
pub async fn catalog(pool: &PgPool, tenant: Uuid) -> AppResult<Vec<Value>> {
    let ids:Vec<Uuid>=sqlx::query_scalar("SELECT o.id FROM credential_objects o JOIN credential_bundles b ON b.tenant_id=o.tenant_id AND b.id=o.bundle_id JOIN tasks t ON t.tenant_id=b.tenant_id AND t.id=b.source_task_id WHERE o.tenant_id=$1 AND COALESCE(t.contract->>'model_access','')<>'blocked' ORDER BY o.namespace,o.variable,o.id")
        .bind(tenant).fetch_all(pool).await.map_err(db)?;
    let mut objects = Vec::new();
    for id in ids {
        objects.push(metadata(pool, tenant, id).await?);
    }
    Ok(objects)
}
/// Runtime reads never deserialize the old multi-service Vault record.
pub async fn read(s: &AppState, tenant: Uuid, id: Uuid, version: i64) -> AppResult<String> {
    let header = metadata(&s.pool, tenant, id).await?;
    if header["version"] != version {
        return Err(AppError::bad("credential_object_version_unconfirmed"));
    }
    let record = s
        .vault
        .get::<Field>(&format!("usersecrets/objects/{id}"))
        .await?
        .ok_or_else(missing)?;
    if record.version as i64 != version
        || record.value.tenant_id != tenant
        || json!(record.value.bundle_id) != header["bundle_id"]
        || record.value.variable != header["variable"]
        || record.value.source_sha256 != header["source_sha256"]
    {
        return Err(AppError::bad("credential_object_version_unconfirmed"));
    }
    Ok(record.value.value)
}
pub async fn read_named(
    s: &AppState,
    tenant: Uuid,
    bundle: Uuid,
    variable: &str,
) -> AppResult<Option<String>> {
    let row=sqlx::query("SELECT id,vault_version FROM credential_objects WHERE tenant_id=$1 AND bundle_id=$2 AND variable=$3")
        .bind(tenant).bind(bundle).bind(variable).fetch_optional(&s.pool).await.map_err(db)?;
    match row {
        Some(row) => read(s, tenant, row.get("id"), row.get("vault_version"))
            .await
            .map(Some),
        None => Ok(None),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fields_have_stable_distinct_identities_and_account_namespaces() {
        let b = Uuid::new_v4();
        assert_eq!(object_id(b, "ESET_PASSWORD"), object_id(b, "ESET_PASSWORD"));
        assert_ne!(
            object_id(b, "ESET_PASSWORD"),
            object_id(b, "AWS_SECRET_ACCESS_KEY")
        );
        assert_ne!(
            object_id(b, "ESET_PASSWORD"),
            object_id(Uuid::new_v4(), "ESET_PASSWORD")
        );
        assert_eq!(namespace("AIMS_P2_AWS_SECRET_ACCESS_KEY"), "AIMS_P2_AWS");
        assert_eq!(namespace("PIM_AWS_ACCESS_KEY_ID"), "PIM_AWS");
        assert_eq!(namespace("DLP_DB_PASSWORD"), "DLP_DB");
        assert_eq!(namespace("TENABLE_ONE_ACCESS_KEY"), "TENABLE_ONE");
    }
}
