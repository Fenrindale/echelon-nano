-- Secret values remain exclusively in Vault. Source bundles and prior receipts stay immutable.
CREATE TABLE credential_objects (
 id UUID PRIMARY KEY,
 tenant_id UUID NOT NULL,
 bundle_id UUID NOT NULL,
 variable TEXT NOT NULL,
 namespace TEXT NOT NULL,
 is_secret BOOLEAN NOT NULL,
 is_empty BOOLEAN NOT NULL,
 target_url TEXT,
 vault_version BIGINT NOT NULL CHECK(vault_version > 0),
 created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 UNIQUE(tenant_id,id),
 UNIQUE(tenant_id,bundle_id,variable),
 FOREIGN KEY(tenant_id,bundle_id) REFERENCES credential_bundles(tenant_id,id)
);
CREATE TRIGGER credential_object_immutable BEFORE UPDATE OR DELETE ON credential_objects FOR EACH ROW EXECUTE FUNCTION reject_audit_mutation();
CREATE TRIGGER credential_object_no_truncate BEFORE TRUNCATE ON credential_objects FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
CREATE TABLE credential_object_layouts (
 tenant_id UUID NOT NULL,
 bundle_id UUID NOT NULL,
 object_count INTEGER NOT NULL CHECK(object_count > 0),
 legacy_vault_archive BOOLEAN NOT NULL,
 created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 PRIMARY KEY(tenant_id,bundle_id),
 FOREIGN KEY(tenant_id,bundle_id) REFERENCES credential_bundles(tenant_id,id)
);
CREATE TRIGGER credential_layout_immutable BEFORE UPDATE OR DELETE ON credential_object_layouts FOR EACH ROW EXECUTE FUNCTION reject_audit_mutation();
CREATE TRIGGER credential_layout_no_truncate BEFORE TRUNCATE ON credential_object_layouts FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
