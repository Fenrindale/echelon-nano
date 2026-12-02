# Credential objects and knowledge granularity

## Credential storage

The import file is provenance. Each literal field is an independently addressable object with a deterministic UUID, a pinned Vault KV version, its source collection and variable name. Values live at separate `usersecrets/objects/{id}` Vault paths. PostgreSQL contains only object metadata, field names, safe endpoint metadata and immutable references. It does not contain a secret-value hash or a new plaintext-value column.

Service/account namespaces organize the display and search. They are inferred from field names, are not authorization, and do not combine different AWS accounts or GitLab read/write tokens into one secret object. A usable service connection composes the exact required field objects. A Jenkins check typically selects its URL, username and token objects; unrelated ESET, AWS and email fields remain unavailable to that Work Order.

Handler selects `credential_objects:[{id,version}]` in the full Task contract. Agent can inspect metadata for an explicitly granted object with `credential.inspect {object_id}`. A native `credential.check {object_id:TOKEN_OBJECT_ID,binding_index:0}` additionally verifies grants for every field required by the pinned connection. Revocation is checked before replaying an existing observation. MCP environment bindings use `{name,object_id,version}`. Binding an object and a legacy collection selector at the same time is rejected.

Legacy `{bundle_id,variable}` MCP references and explicitly selected legacy collection grants remain compatible. They resolve to individual objects inside the broker and never deserialize the entire archived secret collection during runtime use. New Handler instructions and the MCP editor use object references. A collection is not a required connector registration or approval step.

Legacy collection inspection still derives its non-secret endpoint/region/mode inventory from the preserved source artifact for compatibility. It does not retrieve the archived whole-file Vault value. Direct identity actions require object grants; an installed shared MCP version is separately authorized by its pinned tool grant and injects the objects pinned in that installation. Disable the MCP installation to revoke that shared capability.

## Migration and preservation

Migration 0024 adds immutable metadata tables. Startup converts previously imported collections by verifying the original artifact hash, the archived Vault record and each independent field round trip before committing the complete layout. Source files, previous encrypted Vault records, existing Work Orders, observations and negative evidence are not rewritten. New imports store only an object index at the source collection path, not a second copy of every secret value.

The database and Vault are not one distributed transaction. Vault writes use CAS with deterministic object identities. An interrupted operation may leave an unpublished Vault object; a retry reuses only an identical value/version. The completed database layout is committed together, so an incomplete collection is not published as migrated. A mismatched value/version fails instead of being overwritten or silently falling back to the old whole-file record.

Original credential artifacts still exist in the immutable artifact database and backups. This change does not claim those historical copies have been erased. OAuth access/refresh tokens remain a single rotating session object: splitting their atomic renewal would break their consistency contract.

## Knowledge audit, 2026-12-01

A read-only audit of the working knowledge database found 1,114 central items (Data 235, Info 738, Intel 141) and 935 Task-local items. Central items already have independent IDs, versions, content, tags and source references. Median content length was 361 characters and the largest was 1,028 characters. No exact content duplicates or normalized character 5-gram Jaccard candidates at 0.6 were found. This is a structural comparison, not proof that every pair expresses a different meaning.

The credential-file bundling defect was not found in the knowledge record layout. There are separate provenance and graph-quality review points:

- All 1,114 central items cite conversation artifacts. This establishes historical provenance; it does not independently verify the external assertions made in those conversations.
- 1,081 items use a source locator spanning multiple messages, up to 200 messages. Source artifacts are at most 139,511 bytes. The central claim is small and independent, but revisiting its precise original evidence may require finding the quoted passage within a wider message range.
- 831 items have no knowledge-to-knowledge relations. Missing edges alone do not invalidate an independent fact, but they are candidates for reviewing shared premises, dependencies and contradictory claims.
- Every central item has reuse metadata. Multi-step procedures and multiple paragraphs are not automatically split: one coherent decision or action may require several steps.

No knowledge item was split, reclassified, published, deleted or given a new truth assessment during this audit. Item/revision fingerprints were unchanged. Any subsequent semantic split must use the existing versioned Master proposal and Analyst/Handler submission boundaries, preserving pinned references and false/failed history.

Run `python scripts/Audit-KnowledgeGranularity.py --tenant-id TENANT_UUID` for a fresh read-only structural audit. When only one tenant exists, the argument can be omitted. Bodies are processed in memory and are not exported; private candidate metadata and fingerprints are written to a new timestamped directory under `.runtime/knowledge-granularity-audits`. Similarity and locator flags are review candidates, never automatic rejection or adoption rules.

## Verification

Use `docker build --target checks .`, the isolated `compose.verify.yaml` PostgreSQL suite, and `scripts/Verify-CredentialObjects.ps1` in a separate port-18432 verification copy. The latter checks independent Vault payloads, import replay, object-only native authentication and MCP execution, field revocation, exact versions, cross-tenant denials and secret masking with owned synthetic credentials. It must never be run against a user corpus or the working database.
