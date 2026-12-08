// v1.78 mechanical split: moved verbatim from src/wal.rs (302-806).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// Logical WAL records
// ---------------------------------------------------------------------------

/// One row version for the WAL: stable id, creator xid, values.
/// (xmax is always 0 at insert time; deletes are separate records.)
///
/// v0.39: `toast` carries the per-cell toast value ids, parallel to
/// `values` (`RowVersion::toast`); `toast_meta` carries the
/// (value id, compressed) provenance for value ids *introduced* by
/// this row, so replay can rebuild `Table::toast_info`. Both are empty
/// for rows that never touched TOAST.
#[derive(Clone, Debug, PartialEq)]
pub struct WalRow {
    pub id: u64,
    pub xmin: u64,
    pub values: Row,
    pub toast: Vec<u32>,
    pub toast_meta: Vec<(u32, u8)>,
}

/// One logical change to the committed database.
#[derive(Clone, Debug, PartialEq)]
pub enum WalRecord {
    CreateTable {
        name: String,
        columns: Vec<(String, ColType)>,
        /// v0.9: s-expr encoded constraints/defaults (sql::encode_constraints).
        constraints: String,
        /// v0.11: creating role.
        owner: String,
        /// v0.11: explicit GRANT entries.
        acl: Vec<WalAcl>,
        /// v0.11: column-level GRANT entries.
        col_acl: Vec<WalColAcl>,
        /// v0.37: table OID (pg_class.oid).
        oid: u32,
        /// v0.37: toast table OID (pg_class.reltoastrelid).
        toast_relid: u32,
        /// v0.41: per-column explicit compression methods as
        /// ToastCompression codes, 0 = default (`col_compression`).
        col_compression: Vec<u8>,
        /// v0.85: named composite type per column (`composite_types`);
        /// empty on old records.
        composite_types: Vec<Option<String>>,
        /// v0.85: domain type per column (`domain_types`); empty on old
        /// records.
        domain_types: Vec<Option<String>>,
        /// v0.85: domain applies to array elements (`domain_elem`); empty
        /// on old records.
        domain_elem: Vec<bool>,
        /// v0.96: inheritance parent links (`inherits`); empty on old
        /// records.
        inherits: Vec<String>,
        /// v1.41: real PG attribute numbers per column (`attnums`) and
        /// the never-reused next-attnum counter (`next_attnum`).
        attnums: Vec<i16>,
        next_attnum: i16,
        /// v1.41: `fillfactor` storage parameter (10–100).
        fillfactor: u8,
        /// v1.80 (`RGSWAL21`): partition metadata. Before v1.80 only
        /// checkpoints carried it, so a crash between checkpoints turned
        /// partitioned tables into plain ones. `None` on `RGSWAL20` logs.
        partition: Option<crate::storage::PartitionInfo>,
        /// v1.93 (`RGSWAL23`): declared bit typmod per column
        /// (`bit_typmods`); empty on older logs.
        bit_typmods: Vec<Option<(i32, bool)>>,
        /// v2.50 (`RGSWAL40`): enum type name per column
        /// (`enum_types`); empty on older logs.
        enum_types: Vec<Option<String>>,
        xmin: u64,
    },
    InsertRows {
        table: String,
        rows: Vec<WalRow>,
    },
    DropTable {
        name: String,
        xmax: u64,
    },
    DeleteRows {
        table: String,
        ids: Vec<u64>,
        /// v0.13: old row values, parallel to `ids` — what the logical
        /// decoder reports for DELETE. (Encoding changed with the
        /// `RGSWAL07` magic bump; old files are refused loudly.)
        old_rows: Vec<WalRow>,
        xmax: u64,
    },
    // --- v0.13: UPDATE as a first-class record (paired old/new values).
    // Replay applies it as delete-old + insert-new, exactly like the
    // DeleteRows+InsertRows pair it replaces; the logical decoder
    // reports it as a single UPDATE with old and new tuples.
    UpdateRows {
        table: String,
        old: Vec<WalRow>,
        new: Vec<WalRow>,
        xmax: u64,
    },
    // --- v0.8: index DDL. Index *contents* need no records: replay
    // rebuilds them from the row records (CreateIndex scans the table;
    // InsertRows maintains live indexes), and checkpoints serialize them.
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
        /// v0.9: constraint-owned backing index.
        internal: bool,
        /// v0.88: per-key-column DESC flags (parallel to `columns`).
        desc: Vec<bool>,
        /// v0.88: per-key-column NULLS FIRST flags (parallel to
        /// `columns`).
        nulls_first: Vec<bool>,
        /// v0.88: per-key-column expression source (`Some`) vs plain
        /// column (`None`); parallel to `columns`.
        exprs: Vec<Option<String>>,
        /// v0.88: partial-index predicate source, if any.
        predicate: Option<String>,
        /// v1.99: per-key-column collation names (`COLLATE name`);
        /// parallel to `columns`.
        collates: Vec<Option<String>>,
        /// v1.99: per-key-column operator classes; parallel to
        /// `columns`.
        opclasses: Vec<Option<String>>,
        /// v2.08 (RGSWAL30): NULLS NOT DISTINCT unique index;
        /// trailing field, present only in RGSWAL30+ images.
        nulls_not_distinct: bool,
        /// v2.31 (RGSWAL36): WITHOUT OVERLAPS (GiST exclusion)
        /// backing index; trailing field, RGSWAL36+ only.
        without_overlaps: bool,
        /// v2.31 (RGSWAL37): standalone USING gist index;
        /// trailing field, RGSWAL37+ only.
        gist: bool,
        /// v2.29 (RGSWAL35): parent partitioned index name for a
        /// physical child index; trailing field, present only in
        /// RGSWAL35+ images.
        parent_index: Option<String>,
        /// v2.29 (RGSWAL35): INCLUDE column names; trailing field,
        /// present only in RGSWAL35+ images.
        include_names: Vec<String>,
        /// v2.44 (RGSWAL38): EXCLUDE-constraint backing index;
        /// trailing fields, RGSWAL38+ only.
        exclusion: bool,
        /// v2.44 (RGSWAL38): per-key-column exclusion operators;
        /// parallel to `columns`.
        excl_ops: Vec<String>,
        xmin: u64,
    },
    DropIndex {
        name: String,
        xmax: u64,
    },
    // --- v0.9: ALTER TABLE swaps the table version (new columns and/or
    // constraint metadata); the row data is unchanged.
    AlterTable {
        name: String,
        columns: Vec<(String, ColType)>,
        constraints: String,
        /// True for pure-metadata alters: replay moves the old version's
        /// rows into the new version (the superseded version is left
        /// empty, exactly as the live alter_swap leaves it — v2.45).
        /// False for ADD/DROP COLUMN: rows are rewritten and flow
        /// through InsertRows records instead.
        copy_rows: bool,
        /// v0.11: owner and ACL travel with every alter (grants and
        /// OWNER TO reuse the alter machinery).
        owner: String,
        acl: Vec<WalAcl>,
        /// v0.11: column-level GRANT entries.
        col_acl: Vec<WalColAcl>,
        /// v0.37: TOAST metadata (SET STORAGE / SET (...) alters).
        oid: u32,
        toast_relid: u32,
        toast_target: u32,
        col_storage: Vec<u8>,
        /// v0.41: per-column explicit compression methods as
        /// ToastCompression codes, 0 = default (`col_compression`).
        col_compression: Vec<u8>,
        /// v0.85: named composite type per column (`composite_types`);
        /// empty on old records.
        composite_types: Vec<Option<String>>,
        /// v0.85: domain type per column (`domain_types`); empty on old
        /// records.
        domain_types: Vec<Option<String>>,
        /// v0.85: domain applies to array elements (`domain_elem`); empty
        /// on old records.
        domain_elem: Vec<bool>,
        /// v0.96: inheritance parent links (`inherits`); empty on old
        /// records.
        inherits: Vec<String>,
        /// v1.41: real PG attribute numbers per column (`attnums`),
        /// the never-reused next-attnum counter, and `fillfactor`.
        attnums: Vec<i16>,
        next_attnum: i16,
        fillfactor: u8,
        next_value_id: u32,
        /// (value_id, compression-method-code) pairs.
        toast_info: Vec<(u32, u8)>,
        /// v1.80 (`RGSWAL21`): partition metadata (ATTACH, PARTITION OF,
        /// and DROP COLUMN key shifts all version the table through this
        /// record). `None` on `RGSWAL20` logs.
        partition: Option<crate::storage::PartitionInfo>,
        /// v1.93 (`RGSWAL23`): declared bit typmod per column
        /// (`bit_typmods`); empty on older logs.
        bit_typmods: Vec<Option<(i32, bool)>>,
        /// v2.50 (`RGSWAL40`): enum type name per column
        /// (`enum_types`); empty on older logs.
        enum_types: Vec<Option<String>>,
        xmin: u64,
    },
    CreateView {
        name: String,
        query: String,
        col_aliases: Vec<String>,
        deps: Vec<String>,
        /// v0.11: creating role.
        owner: String,
        /// v1.95 (RGSWAL25): view options.
        security_invoker: bool,
        /// v2.18: tri-state; persisted byte unchanged (see
        /// storage::CheckOption — legacy 1 decodes as Cascaded).
        check_option: crate::storage::CheckOption,
        /// v2.14 (RGSWAL33): the view's triggers, encoded with
        /// sql::encode_triggers; empty on RGSWAL32- images.
        triggers: String,
        xmin: u64,
    },
    DropView {
        name: String,
        xmax: u64,
    },
    /// v2.14 (RGSWAL33): a view's trigger list changed (CREATE /
    /// DROP / ALTER TRIGGER on a view). Carries the full new list,
    /// encoded with sql::encode_triggers.
    AlterViewTriggers {
        name: String,
        triggers: String,
        xmin: u64,
    },
    /// v2.23 (RGSWAL34): an operator-class registry change (CREATE
    /// / DROP OPERATOR CLASS, ALTER ... SET SCHEMA). Carries the
    /// complete post-change entry for (name, method); `None`
    /// removes it. The registry is routing-critical state (a lost
    /// class silently degrades custom-opclass hash routing to the
    /// default hash), so unlike rules it is WAL-logged, not
    /// checkpoint-only.
    OpClassSet {
        name: String,
        method: String,
        def: Option<crate::storage::OpClassDef>,
        xmin: u64,
    },
    CreateSequence {
        name: String,
        seq: WalSequence,
        xmin: u64,
    },
    DropSequence {
        name: String,
        xmax: u64,
    },
    AlterSequence {
        name: String,
        seq: WalSequence,
        xmin: u64,
    },
    /// A committed nextval advance. Not transactional by design (like
    /// Postgres): replay always applies it.
    SeqAdvance {
        name: String,
        last_value: i64,
        is_called: bool,
    },
    // --- v0.11: roles and database ACL ---
    CreateRole {
        name: String,
        role: WalRole,
        xmin: u64,
    },
    DropRole {
        name: String,
        xmax: u64,
    },
    AlterRole {
        name: String,
        role: WalRole,
        xmin: u64,
    },
    DbAcl {
        acl: Vec<WalAcl>,
        xmin: u64,
    },
    /// v1.96 (tag 30): ALTER DEFAULT PRIVILEGES rules, replaced wholesale.
    DefaultAcls {
        rules: Vec<WalDefaultAcl>,
        xmin: u64,
    },
    // --- v0.13: replication slot metadata (non-transactional, like
    // SeqAdvance: replay always applies). Slots are cluster-global.
    ReplSlotCreate {
        name: String,
        plugin: String,
        slot_type: String,
        restart_lsn: u64,
    },
    ReplSlotDrop {
        name: String,
    },
    ReplSlotFlush {
        name: String,
        restart_lsn: u64,
        confirmed_flush_lsn: u64,
    },
    // --- v0.82: type DDL. `CREATE TYPE` carries the full definition so
    // replay rebuilds the catalog entry exactly; `DROP TYPE` removes it.
    CreateType {
        name: String,
        like_base: Option<String>,
        composite: Option<Vec<(String, ColType, Option<String>)>>,
        /// v0.85: domain definition (None for shell/LIKE/composite types).
        domain: Option<WalDomain>,
        /// v1.88: range definition as (RangeElem code, is_multirange);
        /// trailing field, present only in RGSWAL22+ images.
        range: Option<(u8, bool)>,
        /// v2.50: enum definition as ordered (label, sortorder) pairs;
        /// trailing field, present only in RGSWAL40+ images.
        enum_labels: Option<Vec<(String, f32)>>,
        xmin: u64,
    },
    DropType {
        name: String,
        xmax: u64,
    },
    // --- v0.86: function/operator DDL. CREATE carries the full
    // definition so replay rebuilds the catalog entry exactly; DROP
    // removes it. The function body travels as the raw string and is
    // re-parsed on replay.
    CreateFunction {
        name: String,
        arg_names: Vec<Option<String>>,
        arg_types: Vec<String>,
        ret_type: String,
        returns_set: bool,
        lang: u8,
        body: String,
        volatility: u8,
        strict: bool,
        /// v1.96 (RGSWAL26): SECURITY DEFINER.
        security_definer: bool,
        /// v1.96 (RGSWAL26): CREATE PROCEDURE flag.
        is_procedure: bool,
        /// v2.04 (RGSWAL29): RETURNS TABLE declared columns.
        table_cols: Vec<(String, String)>,
        /// v2.12 (RGSWAL31): argument modes (`ArgMode::code` bytes),
        /// parallel to `arg_types`; trailing field, present only in
        /// RGSWAL31+ images (older images decode as all-IN).
        arg_modes: Vec<u8>,
        /// v2.57 (RGSWAL41): parameter DEFAULT expressions as
        /// `encode_expr` s-expr strings, parallel to `arg_types`;
        /// trailing field, present only in RGSWAL41+ images.
        arg_defaults: Vec<Option<String>>,
        xmin: u64,
    },
    DropFunction {
        name: String,
        /// v0.87: the specific overload's argument types.
        arg_types: Vec<String>,
        /// v2.12 finishing (RGSWAL32): the dropped overload's
        /// argument modes, parallel to `arg_types`; trailing field,
        /// present only in RGSWAL32+ images (older images decode as
        /// empty and replay falls back to the types-only key).
        /// Without it, replaying a drop of one of two same-full-types
        /// overloads removed both.
        arg_modes: Vec<u8>,
        xmax: u64,
    },
    CreateOperator {
        name: String,
        defs: Vec<WalOperDef>,
        xmin: u64,
    },
    DropOperator {
        name: String,
        xmax: u64,
    },
    // --- v1.05: the lazy toast-table safety net's reltoastrelid link
    // (`pg_class.reltoastrelid`). Staged by
    // `WriteOp::SetToastRelid`; replay sets the link on the table's
    // live version (creating nothing — the toast table itself rides in
    // its own CreateTable record).
    SetToastRelid {
        name: String,
        toast_relid: u32,
        xmin: u64,
    },
    // --- v2.04 (RGSWAL29): publication DDL. CREATE and ALTER both
    // carry the full publication image (`WalPublication`), so replay
    // is an upsert; DROP removes the entry. Before v2.04 the catalog
    // was transactional via the undo log only and a restart forgot
    // every publication.
    CreatePublication {
        name: String,
        pub_: WalPublication,
        xmin: u64,
    },
    AlterPublication {
        name: String,
        pub_: WalPublication,
        xmin: u64,
    },
    DropPublication {
        name: String,
        xmax: u64,
    },
    // --- v2.59 (RGSWAL42): user-aggregate DDL. Before v2.59 aggregates
    // were checkpoint-only (CHKPT v22), so a crash restart between
    // checkpoints forgot every CREATE AGGREGATE while WAL-logged
    // functions/tables survived — the schedule runner's restart-on-wedge
    // turned that into 45 phantom "function does not exist" failures in
    // the aggregates suite. CREATE carries the full AggDef image under
    // its registry key (name or name\u{1}sig composite); DROP removes
    // exactly that key. RENAME stages as DROP+CREATE.
    CreateAggregate {
        key: String,
        sfunc: String,
        stype: String,
        finalfunc: Option<String>,
        initcond: Option<String>,
        arg_types: Vec<String>,
        owner: String,
        ordered_set: bool,
        hypothetical: bool,
        sort_types: Vec<String>,
        combinefunc: Option<String>,
        serialfunc: Option<String>,
        deserialfunc: Option<String>,
        finalfunc_modify: u8,
        xmin: u64,
    },
    DropAggregate {
        key: String,
        xmax: u64,
    },
}

/// v2.04: plain-data form of a `Publication` for WAL records and
/// checkpoints. Per-table specs travel sorted by key for a
/// deterministic image; row filters travel as s-expr strings
/// (`sql::encode_expr`, the CHECK-constraint encoding).
#[derive(Clone, Debug, PartialEq)]
pub struct WalPublication {
    pub oid: u32,
    pub comment: Option<String>,
    pub owner: String,
    pub all_tables: bool,
    pub all_sequences: bool,
    pub except_tables: Vec<String>,
    pub tables: Vec<String>,
    pub schemas: Vec<String>,
    pub pubinsert: bool,
    pub pubupdate: bool,
    pub pubdelete: bool,
    pub pubtruncate: bool,
    pub via_partition_root: bool,
    pub publish_generated_columns: String,
    /// (lowercased table key, column list, filter s-expr).
    pub specs: Vec<(String, Option<Vec<String>>, Option<String>)>,
}

impl WalPublication {
    pub fn of(p: &crate::storage::Publication) -> Self {
        let mut specs: Vec<(String, Option<Vec<String>>, Option<String>)> = p
            .table_specs
            .iter()
            .map(|(k, s)| {
                (
                    k.clone(),
                    s.cols.clone(),
                    s.filter.as_ref().map(crate::sql::encode_expr),
                )
            })
            .collect();
        specs.sort_by(|a, b| a.0.cmp(&b.0));
        WalPublication {
            oid: p.oid,
            comment: p.comment.clone(),
            owner: p.owner.clone(),
            all_tables: p.all_tables,
            all_sequences: p.all_sequences,
            except_tables: p.except_tables.clone(),
            tables: p.tables.clone(),
            schemas: p.schemas.clone(),
            pubinsert: p.pubinsert,
            pubupdate: p.pubupdate,
            pubdelete: p.pubdelete,
            pubtruncate: p.pubtruncate,
            via_partition_root: p.via_partition_root,
            publish_generated_columns: p.publish_generated_columns.clone(),
            specs,
        }
    }

    pub fn into_publication(self, name: String) -> crate::storage::Publication {
        let mut table_specs =
            std::collections::HashMap::with_hasher(crate::fxhash::FxBuildHasher::default());
        for (k, cols, filter) in self.specs {
            let filter = filter
                .as_deref()
                .map(crate::sql::decode_expr)
                .transpose()
                .ok()
                .flatten();
            table_specs.insert(k, crate::storage::PubTableSpec { cols, filter });
        }
        crate::storage::Publication {
            name,
            oid: self.oid,
            comment: self.comment,
            owner: self.owner,
            all_tables: self.all_tables,
            all_sequences: self.all_sequences,
            except_tables: self.except_tables,
            tables: self.tables,
            schemas: self.schemas,
            pubinsert: self.pubinsert,
            pubupdate: self.pubupdate,
            pubdelete: self.pubdelete,
            pubtruncate: self.pubtruncate,
            via_partition_root: self.via_partition_root,
            publish_generated_columns: self.publish_generated_columns,
            table_specs,
        }
    }
}

/// v0.86: one operator definition in WAL/checkpoint form.
#[derive(Clone, Debug, PartialEq)]
pub struct WalOperDef {
    pub procedure: String,
    pub leftarg: Option<String>,
    pub rightarg: Option<String>,
    pub commutator: Option<String>,
    pub negator: Option<String>,
    pub hashes: bool,
    pub merges: bool,
}

/// One GRANT entry in WAL/checkpoint form (v0.11).
#[derive(Clone, Debug, PartialEq)]
pub struct WalAcl {
    pub role: String,
    pub privs: u32,
    /// v1.96 (RGSWAL26): grant-option bits and grantor.
    pub grant_option: u32,
    pub grantor: String,
}

/// v0.85: a domain definition in WAL/checkpoint form. CHECKs and the
/// DEFAULT travel as s-expr strings (`sql::encode_domain_checks` /
/// `encode_domain_default`); the base type uses the binary `col_type`
/// codec.
#[derive(Clone, Debug, PartialEq)]
pub struct WalDomain {
    pub base: ColType,
    pub base_named: Option<String>,
    pub base_domain: Option<String>,
    pub checks: String,
    pub not_null: bool,
    pub default: String,
}

impl WalAcl {
    pub fn of(e: &crate::storage::AclEntry) -> Self {
        WalAcl {
            role: e.role.clone(),
            privs: e.privs,
            grant_option: e.grant_option,
            grantor: e.grantor.clone(),
        }
    }
    pub fn into_entry(self) -> crate::storage::AclEntry {
        crate::storage::AclEntry {
            role: self.role,
            privs: self.privs,
            grant_option: self.grant_option,
            grantor: self.grantor,
        }
    }
}

/// One column-level GRANT entry in WAL/checkpoint form (v0.11).
#[derive(Clone, Debug, PartialEq)]
pub struct WalColAcl {
    pub role: String,
    pub privs: u32,
    pub columns: Vec<String>,
    /// v1.96 (RGSWAL26): grant-option bits and grantor.
    pub grant_option: u32,
    pub grantor: String,
}

impl WalColAcl {
    pub fn of(e: &crate::storage::ColAclEntry) -> Self {
        WalColAcl {
            role: e.role.clone(),
            privs: e.privs,
            columns: e.columns.clone(),
            grant_option: e.grant_option,
            grantor: e.grantor.clone(),
        }
    }
    pub fn into_entry(self) -> crate::storage::ColAclEntry {
        crate::storage::ColAclEntry {
            role: self.role,
            privs: self.privs,
            columns: self.columns,
            grant_option: self.grant_option,
            grantor: self.grantor,
        }
    }
}

/// A SCRAM verifier in WAL/checkpoint form (v0.11).
#[derive(Clone, Debug, PartialEq)]
pub struct WalVerifier {
    pub iterations: u32,
    pub salt: Vec<u8>,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
}

impl WalVerifier {
    pub fn of(v: &crate::crypto::ScramVerifier) -> Self {
        WalVerifier {
            iterations: v.iterations,
            salt: v.salt.clone(),
            stored_key: v.stored_key,
            server_key: v.server_key,
        }
    }
    pub fn into_verifier(self) -> crate::crypto::ScramVerifier {
        crate::crypto::ScramVerifier {
            iterations: self.iterations,
            salt: self.salt,
            stored_key: self.stored_key,
            server_key: self.server_key,
        }
    }
}

/// A role's durable attributes in WAL/checkpoint form (v0.11). The name
/// itself rides in the enclosing record.
#[derive(Clone, Debug, PartialEq)]
pub struct WalRole {
    pub password: Option<WalVerifier>,
    pub can_login: bool,
    pub superuser: bool,
    pub connlimit: i32,
    pub memberships: Vec<WalMembership>,
    pub valid_until: Option<String>,
    /// v1.95: BYPASSRLS (trailing; RGSWAL25).
    pub bypassrls: bool,
    /// v1.96 (RGSWAL26): rolinherit + membership options + createrole/createdb.
    pub inherit: bool,
    pub createrole: bool,
    pub createdb: bool,
    /// v1.96 finishing pass (RGSWAL27): rolreplication, trailing.
    pub replication: bool,
}

/// v1.96: WAL form of one default-privilege rule.
#[derive(Clone, Debug, PartialEq)]
pub struct WalDefaultAcl {
    pub creator: String,
    pub kind: u8,
    pub grantee: String,
    pub privs: u32,
    /// v1.96 (RGSWAL26): IN SCHEMA target ("" = global).
    pub schema: String,
}

impl WalDefaultAcl {
    pub fn of(d: &crate::storage::DefaultAcl) -> Self {
        WalDefaultAcl {
            creator: d.creator.clone(),
            kind: d.kind as u8,
            grantee: d.grantee.clone(),
            privs: d.privs,
            schema: d.schema.clone(),
        }
    }
    pub fn into_rule(self) -> crate::storage::DefaultAcl {
        crate::storage::DefaultAcl {
            creator: self.creator,
            kind: self.kind as char,
            grantee: self.grantee,
            privs: self.privs,
            schema: self.schema,
        }
    }
}

/// WAL form of one `GRANT group TO member` edge.
#[derive(Clone, Debug, PartialEq)]
pub struct WalMembership {
    pub role: String,
    pub grantor: String,
    pub admin: bool,
    pub inherit: bool,
    pub set: bool,
}

impl WalRole {
    pub fn of(r: &crate::storage::Role) -> Self {
        WalRole {
            password: r.password.as_ref().map(WalVerifier::of),
            can_login: r.can_login,
            superuser: r.superuser,
            bypassrls: r.bypassrls,
            inherit: r.inherit,
            createrole: r.createrole,
            createdb: r.createdb,
            replication: r.replication,
            connlimit: r.connlimit,
            memberships: r
                .memberships
                .iter()
                .map(|m| WalMembership {
                    role: m.role.clone(),
                    grantor: m.grantor.clone(),
                    admin: m.admin,
                    inherit: m.inherit,
                    set: m.set,
                })
                .collect(),
            valid_until: r.valid_until.clone(),
        }
    }
}

/// Plain-data form of a Sequence for WAL records and checkpoints.
#[derive(Clone, Debug, PartialEq)]
pub struct WalSequence {
    pub name: String,
    /// v0.99: sequence data type (0 = smallint, 1 = integer, 2 = bigint).
    pub seq_type: u8,
    pub start: i64,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub cycle: bool,
    /// v0.98: CACHE size (Postgres default 1). Stored for catalog
    /// fidelity; the engine hands out values one at a time.
    pub cache: i64,
    /// Last value returned by nextval; i64::MIN sentinel = never called.
    pub current: i64,
    pub current_is_set: bool,
    pub is_called: bool,
    /// v0.11: owning role and explicit USAGE grants.
    pub owner: String,
    pub acl: Vec<WalAcl>,
    /// v0.65: serial ownership (table, column, temp_session).
    pub owned_by: Option<(String, String, Option<u64>)>,
}

impl WalSequence {
    pub fn of(s: &crate::storage::Sequence) -> Self {
        WalSequence {
            name: s.name.clone(),
            seq_type: match s.seq_type {
                crate::sql::SeqType::SmallInt => 0,
                crate::sql::SeqType::Integer => 1,
                crate::sql::SeqType::BigInt => 2,
            },
            start: s.start,
            increment: s.increment,
            min_value: s.min_value,
            max_value: s.max_value,
            cycle: s.cycle,
            cache: s.cache,
            current: s.current.unwrap_or(i64::MIN),
            current_is_set: s.current.is_some(),
            is_called: s.is_called,
            owner: s.owner.clone(),
            acl: s.acl.iter().map(WalAcl::of).collect(),
            owned_by: s.owned_by.clone(),
        }
    }

    pub fn into_sequence(self, created_xmin: u64) -> crate::storage::Sequence {
        crate::storage::Sequence {
            name: self.name,
            seq_type: match self.seq_type {
                0 => crate::sql::SeqType::SmallInt,
                1 => crate::sql::SeqType::Integer,
                _ => crate::sql::SeqType::BigInt,
            },
            start: self.start,
            increment: self.increment,
            min_value: self.min_value,
            max_value: self.max_value,
            cycle: self.cycle,
            cache: self.cache,
            current: if self.current_is_set {
                Some(self.current)
            } else {
                None
            },
            is_called: self.is_called,
            created_xmin,
            dropped_xmax: 0,
            owner: self.owner,
            acl: self.acl.into_iter().map(WalAcl::into_entry).collect(),
            owned_by: self.owned_by,
        }
    }
}
