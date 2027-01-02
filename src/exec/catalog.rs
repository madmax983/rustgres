// v1.78 mechanical split: moved verbatim from src/exec.rs (22621-25973).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// v0.37: pg_class (virtual). A real table by the same name takes
// precedence, like pg_stats. Exposes oid, relname, and reltoastrelid
// for TOAST introspection. OIDs are Int (rustgres has no separate OID
// type); reltoastrelid is 0 when the table has no toast table.
// ---------------------------------------------------------------------------

pub(crate) fn pg_class_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("relname", ColType::Text),
        ("reltoastrelid", ColType::Int),
        // v1.00: relkind — 'p' for partitioned tables (PG19
        // RELKIND_PARTITIONED_TABLE), 'r' for ordinary tables and leaf
        // partitions (RELKIND_RELATION).
        ("relkind", ColType::SingleChar),
        // v1.95: RLS flags (PG19 pg_class.relrowsecurity /
        // relforcerowsecurity), appended to the bounded subset.
        ("relrowsecurity", ColType::Bool),
        ("relforcerowsecurity", ColType::Bool),
        // v2.29: appended index-family columns (positions of the
        // existing six are unchanged). relhassubclass — the relation
        // has subclasses in pg_inherits (partitions, inheritance
        // children, or child indexes for a partitioned index);
        // relnamespace — 2200 (public) for user objects, 11
        // (pg_catalog) for the well-known catalog rows; relam — the
        // access method oid (403 btree for indexes, 2 heap for
        // tables, 0 otherwise).
        ("relhassubclass", ColType::Bool),
        ("relnamespace", ColType::Int),
        ("relam", ColType::Int),
        // v2.33: appended statistics fields (PG19 pg_class
        // relpages / reltuples / relallvisible / relallfrozen),
        // maintained in Database.rel_stats.
        ("relpages", ColType::Int),
        ("reltuples", ColType::Float4),
        ("relallvisible", ColType::Int),
        ("relallfrozen", ColType::Int),
        // v2.49: relfilenode (appended; PG19 pg_class) — the
        // create_index reindex_before/after CTAS family selects it.
        // Value: the relation's OID (this engine has no separate
        // filenode numbering; REINDEX generation changes are not
        // modeled, so before/after comparisons see it unchanged).
        ("relfilenode", ColType::Int),
        // v2.54: relpersistence (appended; PG19 pg_class) — 'p'
        // permanent, 't' temporary, 'u' unlogged (Database::
        // unlogged_tables, maintained by CREATE / SET LOGGED /
        // SET UNLOGGED).
        ("relpersistence", ColType::SingleChar),
        // v2.54: reltablespace (appended; PG19 pg_class) — 0 for
        // every relation (all objects live in the database's
        // default tablespace in this engine).
        ("reltablespace", ColType::Int),
        // v2.65: reloptions (appended; PG19 pg_class text[]) —
        // NULL except for views with explicitly-set options
        // (Database::view_reloptions).
        ("reloptions", ColType::Array(ArrayElem::Text)),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_class".to_string(),
        name: n.to_string(),
        ty,

        hidden: false,
        src_ord: 0,
    })
    .collect()
}

/// v2.33: the four pg_class statistics cells (relpages, reltuples,
/// relallvisible, relallfrozen) for one pg_class row, from
/// Database.rel_stats with PG19's per-kind defaults: partitioned
/// tables report relpages = -1, fresh indexes 1/0/0/0, everything
/// else 0/-1/0/0.
fn rel_stats_cells(db: &Database, key: &str, relkind: u8) -> Vec<Value> {
    let def = match relkind {
        b'p' => RelStats {
            relpages: -1,
            ..RelStats::default()
        },
        b'i' | b'I' => RelStats {
            relpages: 1,
            reltuples: 0.0,
            relallvisible: 0,
            relallfrozen: 0,
        },
        _ => RelStats::default(),
    };
    let rs = db.rel_stats.get(key).copied().unwrap_or(def);
    vec![
        Value::Int(rs.relpages),
        Value::Float4(rs.reltuples),
        Value::Int(rs.relallvisible),
        Value::Int(rs.relallfrozen),
    ]
}

/// v2.35: a relation storage key's namespace OID — the schema the
/// key was created under (obj_schema attribution, else the dotted
/// prefix, else public), via the shared schema_oid mapping that
/// `'name'::regnamespace` also uses, so the two compare equal.
fn relnamespace_oid(db: &Database, key: &str) -> i64 {
    if let Some(s) = db.obj_schema.get(key) {
        return schema_oid(s);
    }
    if let Some((sch, _)) = key.rsplit_once('.') {
        return schema_oid(sch);
    }
    2200
}

/// v2.65: is this view a temporary view for pg_class purposes —
/// any dependency (transitively, through other views) is one of
/// the session's temp tables (PG19 RangeVarAdjustRelationPersistence:
/// a view over temp objects is itself temp).
/// v2.65: public wrapper for the pg_views scan (rules.rs).
/// v2.65: key-aware temp check — a view stored under a pg_temp.*
/// key (CREATE TEMP VIEW) is temporary regardless of its deps;
/// otherwise the dep walk decides (temp table / temp sequence /
/// temp view, transitively).
pub(crate) fn view_is_temp_key(db: &Database, session: u64, key: &str, v: &ViewDef) -> bool {
    key.starts_with("pg_temp.") || view_is_temp(db, session, v)
}

fn view_is_temp(db: &Database, session: u64, v: &ViewDef) -> bool {
    let mut frontier: Vec<&str> = v.deps.iter().map(|d| d.as_str()).collect();
    let mut seen: std::collections::HashSet<&str> = frontier.iter().copied().collect();
    while let Some(d) = frontier.pop() {
        if db.is_temp_table(session, d) || db.is_temp_sequence(session, d) {
            return true;
        }
        // Dep names are as written in the view's query; the dep
        // view may be stored under a schema-qualified key.
        let dep_views = db
            .views
            .get(d)
            .or_else(|| db.view_suffix_key(d).and_then(|k| db.views.get(k.as_str())));
        if let Some(dep_v) = dep_views.and_then(|vs| vs.iter().find(|x| x.dropped_xmax == 0)) {
            for dd in &dep_v.deps {
                if seen.insert(dd.as_str()) {
                    frontier.push(dd.as_str());
                }
            }
        }
    }
    false
}

/// v2.71: map of toast-table storage key -> owning table storage
/// key, built once per pg_class scan (a per-row rescan of the whole
/// catalog made pg_class quadratic — the v2.71 first cut ground the
/// full schedule's alter_table suite to a crawl).
fn toast_parent_map(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    if db.rel_reloptions.is_empty() {
        return map;
    }
    for tname in db.tables.keys() {
        if !db.rel_reloptions.contains_key(tname) {
            continue;
        }
        let Some(t) = db.find_table(tname, snap, &[own], session) else {
            continue;
        };
        map.insert(crate::exec::dml::toast_table_name(t.oid), tname.clone());
    }
    map
}

/// v2.71: render one relation's pg_class.reloptions cell from the
/// rel_reloptions registry. Heap options render on the table's own
/// row; `toast.*` options render (prefix stripped) on the toast
/// table's row. NULL when nothing was ever set.
fn rel_reloptions_cell(
    db: &Database,
    toast_parents: &std::collections::HashMap<String, String>,
    key: Option<&str>,
) -> Value {
    let Some(key) = key else { return Value::Null };
    if key.starts_with("pg_toast.pg_toast_") {
        if let Some(parent) = toast_parents.get(key) {
            if let Some(opts) = db.rel_reloptions.get(parent) {
                let items: Vec<String> = opts
                    .iter()
                    .filter_map(|(n, v)| n.strip_prefix("toast.").map(|b| format!("{}={}", b, v)))
                    .collect();
                if !items.is_empty() {
                    return text_array(items);
                }
            }
        }
        return Value::Null;
    }
    match db.rel_reloptions.get(key) {
        Some(opts) => {
            let items: Vec<String> = opts
                .iter()
                .filter(|(n, _)| !n.starts_with("toast."))
                .map(|(n, v)| format!("{}={}", n, v))
                .collect();
            if items.is_empty() {
                Value::Null
            } else {
                text_array(items)
            }
        }
        None => Value::Null,
    }
}

pub(crate) fn pg_class_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_class_schema();
    let mut rows = Vec::new();
    // v2.71: storage key per row, parallel to `rows`, so the
    // trailing reloptions cell can be rendered per relation.
    let mut row_keys: Vec<Option<String>> = Vec::new();
    // Sort by name for deterministic output.
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    // v2.29: superclass name set (partition parents + inheritance
    // parents) for relhassubclass, computed once.
    let mut superclasses: std::collections::HashSet<String> = std::collections::HashSet::new();
    for n in &names {
        if let Some(t) = db.find_table(n, snap, &[own], session) {
            if let Some(p) = &t.partition {
                if let Some(parent) = &p.parent {
                    superclasses.insert(parent.clone());
                }
            }
            for parent in &t.inherits {
                superclasses.insert(parent.clone());
            }
        }
    }
    for name in names {
        // Only the live version is visible in pg_class.
        let Some(t) = db.find_table(name, snap, &[own], session) else {
            continue;
        };
        // Skip the toast tables themselves? No — PG lists them in
        // pg_class too. Include everything.
        // v1.00: relkind — 'p' for partitioned tables, 'r' otherwise.
        // v1.42: 't' for TOAST tables (PG19 RELKIND_TOASTVALUE,
        // pg_class.h: "for out-of-line values"). Toast tables are
        // named `pg_toast.pg_toast_<oid>` (see toast_table_name).
        let relkind = if t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
            Value::SingleChar(b'p')
        } else if db.foreign_tables.contains_key(name.as_str()) {
            // v2.36: foreign tables report relkind 'f'.
            Value::SingleChar(b'f')
        } else if name.starts_with("pg_toast.pg_toast_") {
            Value::SingleChar(b't')
        } else {
            Value::SingleChar(b'r')
        };
        // v2.29: relhassubclass — any partition child or plain
        // inheritance child makes this relation a superclass.
        let has_subclass = t.partition.as_ref().is_some_and(|p| !p.children.is_empty())
            || superclasses.contains(name.as_str());
        let kind_byte = match &relkind {
            Value::SingleChar(b) => *b,
            _ => b'r',
        };
        let mut cells = vec![
            Value::Int(t.oid as i64),
            // v2.04: relname is never schema-qualified in PG
            // (the schema rides in relnamespace); storage keys
            // here are dotted for schema tables.
            Value::text(name.rsplit('.').next().unwrap_or(name.as_str())),
            Value::Int(t.toast_relid as i64),
            relkind,
            Value::Bool(t.rls_enabled),
            Value::Bool(t.rls_forced),
            Value::Bool(has_subclass),
            Value::Int(relnamespace_oid(db, name)),
            Value::Int(2),
        ];
        cells.extend(rel_stats_cells(db, name, kind_byte));
        cells.push(Value::Int(t.oid as i64));
        // v2.54: relpersistence — unlogged tables report 'u'.
        cells.push(Value::SingleChar(if db.unlogged_tables.contains(name) {
            b'u'
        } else {
            b'p'
        }));
        cells.push(Value::Int(0));
        rows.push(QRow {
            cells: Row::new(cells),
            prov: Vec::new(),
        });
        row_keys.push(Some(name.to_string()));
    }
    // v2.35: this session's temp tables are pg_class relations too
    // (relkind 'r'; relnamespace is the temp schema's oid — the
    // engine's schema_oid("pg_temp") stand-in).
    if let Some(tmps) = db.temp_tables.get(&session) {
        let mut tnames: Vec<&String> = tmps.keys().collect();
        tnames.sort();
        for name in tnames {
            let Some(t) = tmps.get(name) else { continue };
            let mut cells = vec![
                Value::Int(t.oid as i64),
                Value::text(name.rsplit('.').next().unwrap_or(name.as_str())),
                Value::Int(t.toast_relid as i64),
                Value::SingleChar(b'r'),
                Value::Bool(t.rls_enabled),
                Value::Bool(t.rls_forced),
                Value::Bool(false),
                Value::Int(crate::exec::catalog::schema_oid("pg_temp")),
                Value::Int(2),
            ];
            cells.extend(rel_stats_cells(db, name, b'r'));
            cells.push(Value::Int(t.oid as i64));
            cells.push(Value::SingleChar(b't'));
            cells.push(Value::Int(0));
            rows.push(QRow {
                cells: Row::new(cells),
                prov: Vec::new(),
            });
            row_keys.push(Some(name.to_string()));
        }
    }
    // v2.29: index rows (relkind 'i', or 'I' for a partitioned
    // index). OIDs come from the shared synthetic index_oid_map so
    // pg_index.indexrelid and pg_inherits links join exactly.
    {
        let defs = visible_index_defs(db, snap, own, session);
        let oids = index_oid_map_from(db, &defs);
        let parents_with_children: std::collections::HashSet<&str> = defs
            .iter()
            .filter_map(|d| d.parent_index.as_deref())
            .collect();
        for d in &defs {
            let on_partitioned = db
                .find_table(&d.table, snap, &[own], session)
                .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.is_partitioned));
            let kind_byte = if on_partitioned { b'I' } else { b'i' };
            let mut cells = vec![
                Value::Int(oids.get(&d.name).copied().unwrap_or(0)),
                Value::text(d.name.rsplit('.').next().unwrap_or(d.name.as_str())),
                Value::Int(0),
                Value::SingleChar(kind_byte),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(parents_with_children.contains(d.name.as_str())),
                Value::Int(relnamespace_oid(db, &d.table)),
                // v2.31: GiST (783) for WITHOUT OVERLAPS and
                // standalone USING gist indexes.
                Value::Int(if d.without_overlaps || d.gist {
                    783
                } else {
                    403
                }),
            ];
            cells.extend(rel_stats_cells(db, &d.name, kind_byte));
            // v2.62: a partitioned index (relkind 'I') has no
            // storage of its own in PG19 — relfilenode is 0 (the
            // create_index compare_relfilenode_part expectations
            // pin this: 'I' rows read "unchanged" across a REINDEX
            // while the rebuilt leaves read "changed").
            cells.push(Value::Int(if kind_byte == b'I' {
                0
            } else {
                oids.get(&d.name).copied().unwrap_or(0)
            }));
            // v2.54: relpersistence — this session's temp indexes
            // report 't', everything else 'p'.
            cells.push(Value::SingleChar(
                if db
                    .temp_indexes
                    .get(&session)
                    .is_some_and(|m| m.contains_key(&d.name))
                {
                    b't'
                } else {
                    b'p'
                },
            ));
            cells.push(Value::Int(0));
            rows.push(QRow {
                cells: Row::new(cells),
                prov: Vec::new(),
            });
            row_keys.push(Some(d.name.clone()));
        }
    }
    // v1.96: well-known catalog relations with their PG19 oids, so
    // `SELECT oid FROM pg_class WHERE relname = 'pg_authid'` resolves.
    for (cname, coid) in [
        ("pg_authid", 1260i64),
        ("pg_type", 1247),
        ("pg_proc", 1255),
        ("pg_namespace", 2615),
        ("pg_default_acl", 2328),
        ("pg_shdepend", 1211),
        // v2.47: pg_depend's own pg_class row (PG19 oid 2608).
        ("pg_depend", 2608),
        ("pg_largeobject", 2613),
        ("pg_largeobject_metadata", 2995),
        // v2.59: pg_aggregate's own pg_class row (PG19 oid 2600).
        ("pg_aggregate", 2600),
    ] {
        if !rows
            .iter()
            .any(|r| matches!(&r.cells[1], Value::Text(s) if &**s == cname))
        {
            let mut cells = vec![
                Value::Int(coid),
                Value::text(cname),
                Value::Int(0),
                Value::SingleChar(b'r'),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(false),
                Value::Int(11),
                Value::Int(2),
            ];
            cells.extend(rel_stats_cells(db, cname, b'r'));
            cells.push(Value::Int(coid));
            cells.push(Value::SingleChar(b'p'));
            cells.push(Value::Int(0));
            rows.push(QRow {
                cells: Row::new(cells),
                prov: Vec::new(),
            });
            row_keys.push(None);
        }
    }
    // v2.65: view rows (relkind 'v', 'm' for materialized views) —
    // pg_class carried no view rows before this, so relname scans
    // over view namespaces found nothing. OIDs are the engine's
    // deterministic name_oid stand-ins (the same values the
    // regclass cast resolves for views). Rows built before this
    // point get a NULL reloptions cell appended first (the column
    // is last in the schema).
    let toast_parents = toast_parent_map(db, snap, own, session);
    for (r, key) in rows.iter_mut().zip(row_keys.iter()) {
        let mut cells = r.cells.clone().into_cells();
        cells.push(rel_reloptions_cell(db, &toast_parents, key.as_deref()));
        r.cells = Row::new(cells);
    }
    {
        let mut vkeys: Vec<&String> = db.views.keys().collect();
        vkeys.sort();
        for key in vkeys {
            let Some(v) = db.find_view(key, snap, own) else {
                continue;
            };
            let oid = name_oid(key) as i64;
            let temp = view_is_temp_key(db, session, key, v);
            let kind_byte = if v.matview { b'm' } else { b'v' };
            let mut cells = vec![
                Value::Int(oid),
                Value::text(key.rsplit('.').next().unwrap_or(key.as_str())),
                Value::Int(0),
                Value::SingleChar(kind_byte),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(false),
                Value::Int(if temp {
                    schema_oid("pg_temp")
                } else {
                    relnamespace_oid(db, key)
                }),
                Value::Int(0),
            ];
            cells.extend(rel_stats_cells(db, key, kind_byte));
            cells.push(Value::Int(oid));
            cells.push(Value::SingleChar(if temp { b't' } else { b'p' }));
            cells.push(Value::Int(0));
            cells.push(match db.view_reloptions.get(key) {
                Some(opts) if !opts.is_empty() => text_array(
                    opts.iter()
                        .map(|(k, val)| format!("{}={}", k, val))
                        .collect(),
                ),
                _ => Value::Null,
            });
            rows.push(QRow {
                cells: Row::new(cells),
                prov: Vec::new(),
            });
        }
    }
    // v0.95: the virtual pg_class catalog lists itself (OID 1259, like
    // PG19), unless a real table shadows it.
    if !rows
        .iter()
        .any(|r| matches!(&r.cells[1], Value::Text(s) if &**s == "pg_class"))
    {
        let mut cells = vec![
            Value::Int(1259),
            Value::text("pg_class"),
            Value::Int(0),
            // v1.00: the virtual pg_class itself is an ordinary
            // relation ('r').
            Value::SingleChar(b'r'),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Int(11),
            Value::Int(2),
        ];
        cells.extend(rel_stats_cells(db, "pg_class", b'r'));
        cells.push(Value::Int(1259));
        cells.push(Value::SingleChar(b'p'));
        cells.push(Value::Int(0));
        cells.push(Value::Null);
        rows.push(QRow {
            cells: Row::new(cells),
            prov: Vec::new(),
        });
        row_keys.push(None);
        // Keep deterministic order.
        rows.sort_by(|a, b| {
            let an = match &a.cells[1] {
                Value::Text(s) => &**s,
                _ => "",
            };
            let bn = match &b.cells[1] {
                Value::Text(s) => &**s,
                _ => "",
            };
            an.cmp(bn)
        });
    }
    (schema, rows)
}
// ---------------------------------------------------------------------------
// v0.88: pg_attribute (virtual, bounded subset). A real table by the same
// name takes precedence, like pg_stats. Exposes attrelid (the table OID),
// attname, and attnum (1-based column position) — enough for catalog
// introspection queries such as the regression suite's
// `... right join pg_attribute a on a.attrelid = ss2.oid where ...
// and attnum = 1`. This is deliberately not the full PostgreSQL
// pg_attribute (no atttypid/atttypmod/attnotnull/...); those columns
// raise "column does not exist" rather than returning wrong data.
// ---------------------------------------------------------------------------

pub(crate) fn pg_attribute_schema() -> Vec<QCol> {
    [
        ("attrelid", ColType::Int),
        ("attname", ColType::Text),
        ("attnum", ColType::Int),
        // v2.27: appended (bounded subset stays bounded: attnotnull
        // and friends still raise "column does not exist").
        ("attislocal", ColType::Bool),
        ("attinhcount", ColType::SmallInt),
        // v2.28: attidentity ('' / 'a' / 'd'), appended like the
        // v2.27 columns.
        ("attidentity", ColType::Text),
        // v2.54: attisdropped (appended; PG19 pg_attribute). This
        // engine physically removes dropped columns from the table
        // definition, so every scanned attribute is live: false.
        ("attisdropped", ColType::Bool),
        // v2.56: attgenerated ('' / 's' stored / 'v' virtual),
        // appended at the end like the v2.27+ columns.
        ("attgenerated", ColType::Text),
        // v2.62: attstattarget (PG19 int2, BKI_FORCE_NULL: NULL =
        // no explicit statistics target), appended like the rest.
        ("attstattarget", ColType::SmallInt),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_attribute".to_string(),
        name: n.to_string(),
        ty,

        hidden: false,
        src_ord: 0,
    })
    .collect()
}

pub(crate) fn pg_attribute_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_attribute_schema();
    let mut rows = Vec::new();
    // v2.33: attribute rows for the virtual statistics catalogs, so
    // attrelid = 'pg_catalog.pg_statistic'::regclass (etc.) resolves
    // the PG19 column counts (31 / 19 / 17 / 22).
    {
        let catalogs: Vec<(i64, Vec<QCol>)> = vec![
            (2619, pg_statistic_schema()),
            (3996, pg_stats_schema()),
            (3381, pg_statistic_ext_schema()),
            (3997, pg_statistic_ext_data_schema()),
            (3998, pg_stats_ext_schema()),
            (3999, pg_stats_ext_exprs_schema()),
            // v2.36: the foreign-data catalogs.
            (2328, pg_foreign_data_wrapper_schema()),
            (1417, pg_foreign_server_schema()),
            (3118, pg_foreign_table_schema()),
            (1418, pg_user_mapping_schema()),
        ];
        for (relid, cols) in catalogs {
            for (i, c) in cols.iter().enumerate() {
                rows.push(QRow {
                    cells: Row::new(vec![
                        Value::Int(relid),
                        Value::text(c.name.as_str()),
                        Value::Int(i as i64 + 1),
                        Value::Bool(true),
                        Value::Int(0),
                        Value::text(""),
                        Value::Bool(false),
                        // v2.56: attgenerated — catalog columns
                        // are never generated.
                        Value::text(""),
                        // v2.62: attstattarget — never set here.
                        Value::Null,
                    ]),
                    prov: Vec::new(),
                });
            }
        }
    }
    // Sort by table name for deterministic output.
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    for name in names {
        // Only the live version is visible in pg_attribute.
        let Some(t) = db.find_table(name, snap, &[own], session) else {
            continue;
        };
        // v2.54/Bolt: resolved once per table, not once per column
        // -- see `att_inhcount_parents`'s doc comment.
        let inh_parents = super::locality::att_inhcount_parents(db, snap, &[own], session, t);
        for (i, (col_name, _)) in t.columns.iter().enumerate() {
            // v2.27: attinhcount is derived (direct parents carrying
            // the column); attislocal is its zero test (PG19).
            let inh = super::locality::att_inhcount_with(&inh_parents, col_name);
            // attislocal is the stored local-definition bit (a
            // merged INHERITS column stays local in PG19).
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int(t.oid as i64),
                    Value::text(col_name.as_str()),
                    // v1.41: the real PG attnum (never reused after
                    // DROP), not the 1-based column position.
                    Value::Int(t.attnums.get(i).copied().unwrap_or(i as i16 + 1) as i64),
                    Value::Bool(t.att_is_local(i)),
                    Value::Int(inh),
                    // v2.28: attidentity.
                    Value::text(match t.identity_at(i) {
                        b'a' => "a",
                        b'd' => "d",
                        _ => "",
                    }),
                    // v2.54: attisdropped — scanned attributes are
                    // live by construction.
                    Value::Bool(false),
                    // v2.56: attgenerated.
                    Value::text(match t.gen_cols.get(i).and_then(|g| g.as_ref()) {
                        Some((_, true)) => "s",
                        Some((_, false)) => "v",
                        None => "",
                    }),
                    // v2.62: attstattarget (-1 sentinel = NULL).
                    match t.col_stattarget_at(i) {
                        -1 => Value::Null,
                        v => Value::Int(v as i64),
                    },
                ]),
                prov: Vec::new(),
            });
        }
    }
    // v2.62: attribute rows for indexes (PG19 pg_attribute covers
    // every pg_class row): one row per key column (expression keys
    // are named "?column?") plus INCLUDE columns, attrelid = the
    // index's synthetic OID from the shared index_oid_map.
    {
        let defs = visible_index_defs(db, snap, own, session);
        let oids = index_oid_map_from(db, &defs);
        for d in &defs {
            let Some(&roid) = oids.get(&d.name) else {
                continue;
            };
            let targets = db.index_stattargets.get(&d.name);
            let mut push_attr = |attname: String, attnum: i64, target: Option<i32>| {
                rows.push(QRow {
                    cells: Row::new(vec![
                        Value::Int(roid),
                        Value::text(attname),
                        Value::Int(attnum),
                        Value::Bool(true),
                        Value::Int(0),
                        Value::text(""),
                        Value::Bool(false),
                        Value::text(""),
                        match target {
                            Some(v) if v >= 0 => Value::Int(v as i64),
                            _ => Value::Null,
                        },
                    ]),
                    prov: Vec::new(),
                });
            };
            for (i, cn) in d.col_names.iter().enumerate() {
                let is_expr = d.exprs.get(i).cloned().flatten().is_some();
                push_attr(
                    if is_expr {
                        "?column?".to_string()
                    } else {
                        cn.clone()
                    },
                    i as i64 + 1,
                    targets.and_then(|v| v.get(i).copied()),
                );
            }
            for (j, inc) in d.include_names.iter().enumerate() {
                push_attr(inc.clone(), (d.col_names.len() + j + 1) as i64, None);
            }
        }
    }
    (schema, rows)
}
// ---------------------------------------------------------------------------
// v2.29: pg_index / pg_indexes (virtual). Synthesized from the live
// IndexDefs (standalone, constraint-backed, and physical partition
// children alike). Index OIDs are synthetic — 40000+n in index-name
// order over the visible indexes, the pg_constraint (20000) /
// pg_trigger (30000) discipline: stable within a scan and consistent
// across pg_class / pg_index / pg_inherits / regclass /
// pg_get_indexdef because every consumer shares index_oid_map.
// indkey / indclass / indcollation / indoption are int2vector /
// oidvector in PG and display space-separated, so they are carried
// as text in that exact rendering (NOT as {a,b} arrays).
// ---------------------------------------------------------------------------

/// v2.29: every visible index definition (permanent + this session's
/// temp indexes), sorted by name.
pub(crate) fn visible_index_defs(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> Vec<IndexDef> {
    let mut defs: Vec<IndexDef> = db
        .indexes
        .values()
        .filter(|ix| crate::storage::index_visible(&ix.def, snap, &[own]))
        .map(|ix| ix.def.clone())
        .collect();
    if let Some(m) = db.temp_indexes.get(&session) {
        defs.extend(
            m.values()
                .filter(|ix| crate::storage::index_visible(&ix.def, snap, &[own]))
                .map(|ix| ix.def.clone()),
        );
    }
    defs.sort_by(|a, b| a.name.cmp(&b.name));
    defs
}

/// v2.29: synthetic OID per visible index name (40000-based), from an
/// already-fetched `visible_index_defs` list. A caller that also
/// needs the defs themselves should fetch them once and pass a
/// reference here, instead of letting [`index_oid_map`] fetch its
/// own (identically sorted) copy a second time.
pub(crate) fn index_oid_map_from(
    db: &Database,
    defs: &[IndexDef],
) -> std::collections::HashMap<String, i64> {
    defs.iter()
        .enumerate()
        .map(|(i, d)| {
            // v2.34: REINDEX assigns a fresh OID in PG; the
            // per-index generation offsets the positional OID
            // (generation 0 keeps the plain 40000 + position).
            let gen_n = db.index_oid_gen.get(&d.name).copied().unwrap_or(0);
            (d.name.clone(), 40000 + i as i64 + gen_n * 100000)
        })
        .collect()
}

/// v2.29: synthetic OID per visible index name (40000-based).
pub(crate) fn index_oid_map(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> std::collections::HashMap<String, i64> {
    index_oid_map_from(db, &visible_index_defs(db, snap, own, session))
}

/// v2.29: PG19's hard-wired btree opclass oid for a named opclass,
/// when known (pg_opclass.dat oid_symbol entries + pattern ops).
fn opclass_oid_by_name(name: &str) -> Option<i64> {
    Some(match name {
        "int4_ops" | "int_ops" => 1978,
        "int2_ops" => 1979,
        "int8_ops" => 3124,
        "oid_ops" => 1981,
        "numeric_ops" => 3125,
        "text_ops" => 3126,
        "date_ops" => 3122,
        "float8_ops" => 3123,
        "timestamp_ops" => 3128,
        "timestamptz_ops" => 3127,
        "text_pattern_ops" => 4217,
        "varchar_pattern_ops" => 4218,
        "bpchar_pattern_ops" => 4219,
        _ => return None,
    })
}

/// v2.29: default btree opclass oid for a column type (the
/// hard-wired PG19 oids; types whose opclass oid is initdb-assigned
/// in PG fall back to 0 — recorded in v229 scope.md).
fn default_opclass_oid(ty: &ColType) -> i64 {
    match ty {
        ColType::SmallInt => 1979,
        ColType::Int => 1978,
        ColType::BigInt => 3124,
        ColType::Numeric(_) => 3125,
        ColType::Text | ColType::Varchar(_) | ColType::Char(_) => 3126,
        ColType::Date => 3122,
        ColType::Float => 3123,
        ColType::Timestamp => 3128,
        ColType::Timestamptz => 3127,
        ColType::Oid => 1981,
        _ => 0,
    }
}

/// v2.29: is this column type collatable (PG indcollation nonzero)?
fn type_collatable(ty: &ColType) -> bool {
    matches!(
        ty,
        ColType::Text | ColType::Varchar(_) | ColType::Char(_) | ColType::Name
    )
}

/// v2.29: collation oid for a collation name (PG's well-known oids:
/// default 100, C 950, POSIX 951; anything else rides 100).
fn collation_oid(name: Option<&str>) -> i64 {
    match name {
        Some("C") => 950,
        Some("POSIX") => 951,
        _ => 100,
    }
}

/// v2.29: space-separated vector rendering (int2vector/oidvector out).
fn vec_text(items: &[i64]) -> Value {
    Value::text(
        items
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// v2.29: PG's indisvalid for one index definition. A partitioned
/// index (family root or intermediate, i.e. its table is itself
/// partitioned) is valid only when every direct partition child of
/// its table carries a linked child index — an ON ONLY creation
/// starts invalid and becomes valid as children attach (PG19
/// indexcmds.c / ATExecAttachPartition index machinery).
/// v2.70 (D2): a stored `invalid` flag (failed CREATE INDEX
/// CONCURRENTLY leftover) reads invalid until REINDEX clears it.
pub(crate) fn index_is_valid(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
    defs: &[IndexDef],
    d: &IndexDef,
) -> bool {
    if d.invalid {
        return false;
    }
    let Some(t) = db.find_table(&d.table, snap, &[own], session) else {
        return true;
    };
    let Some(p) = &t.partition else {
        return true;
    };
    if !p.is_partitioned {
        return true;
    }
    p.children.iter().all(|child| {
        defs.iter().any(|cd| {
            &cd.table == child
                && cd.parent_index.as_deref() == Some(d.name.as_str())
                // v2.70 (D2): a linked child that is itself invalid
                // (CIC leftover, or an intermediate whose own
                // children are incomplete) keeps the parent invalid
                // (PG19 IndexSetOid / ValidatePartialIndex family).
                && !cd.invalid
                && index_is_valid(db, snap, own, session, defs, cd)
        })
    })
}

pub(crate) fn pg_index_schema() -> Vec<QCol> {
    [
        ("indexrelid", ColType::Int),
        ("indrelid", ColType::Int),
        ("indnatts", ColType::SmallInt),
        ("indnkeyatts", ColType::SmallInt),
        ("indisunique", ColType::Bool),
        ("indnullsnotdistinct", ColType::Bool),
        ("indisprimary", ColType::Bool),
        ("indisexclusion", ColType::Bool),
        ("indimmediate", ColType::Bool),
        ("indisclustered", ColType::Bool),
        ("indisvalid", ColType::Bool),
        ("indcheckxmin", ColType::Bool),
        ("indisready", ColType::Bool),
        ("indislive", ColType::Bool),
        ("indisreplident", ColType::Bool),
        // Vector columns: text carrying the space-separated
        // int2vector/oidvector rendering (see section header).
        ("indkey", ColType::Text),
        ("indcollation", ColType::Text),
        ("indclass", ColType::Text),
        ("indoption", ColType::Text),
        ("indexprs", ColType::Text),
        ("indpred", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_index".to_string(),
        name: n.to_string(),
        ty,
        hidden: false,
        src_ord: 0,
    })
    .collect()
}

pub(crate) fn pg_index_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_index_schema();
    let defs = visible_index_defs(db, snap, own, session);
    let oids = index_oid_map_from(db, &defs);
    let mut rows = Vec::new();
    for d in &defs {
        let Some(t) = db.find_table(&d.table, snap, &[own], session) else {
            continue;
        };
        // indisprimary / constraint deferrability via the owning
        // constraint (the backing index name resolves through
        // constraint_index_name like the rest of the engine).
        let is_child_table = t.partition.as_ref().is_some_and(|p| p.parent.is_some());
        let mut indisprimary = false;
        let mut deferrable = false;
        if let Some(pk) = &t.pkey {
            if super::partition::constraint_index_name(&d.table, pk, true, is_child_table) == d.name
            {
                indisprimary = true;
                deferrable = pk.deferrable;
            }
        }
        if !indisprimary {
            for u in &t.uniques {
                if super::partition::constraint_index_name(&d.table, u, false, is_child_table)
                    == d.name
                {
                    deferrable = u.deferrable;
                    break;
                }
            }
        }
        // v2.44: an exclusion index's indimmediate follows its
        // constraint's deferrable flag (PG19 index.c: exclusion
        // indexes are immediate unless the constraint is
        // DEFERRABLE).
        let excl_deferrable = if d.exclusion {
            t.excls
                .iter()
                .find(|x| x.name == d.name)
                .map(|x| x.deferrable)
        } else {
            None
        };
        // indkey: attnums of keys then INCLUDEs (0 for expressions).
        let attnum_of =
            |pos: usize| -> i64 { t.attnums.get(pos).copied().unwrap_or(pos as i16 + 1) as i64 };
        let mut indkey: Vec<i64> = d
            .cols
            .iter()
            .map(|&c| if c == usize::MAX { 0 } else { attnum_of(c) })
            .collect();
        indkey.extend(d.include_cols.iter().map(|&c| attnum_of(c)));
        // Per-KEY-column vectors (PG19 carries indnkeyatts entries).
        let mut indclass: Vec<i64> = Vec::with_capacity(d.cols.len());
        let mut indcollation: Vec<i64> = Vec::with_capacity(d.cols.len());
        let mut indoption: Vec<i64> = Vec::with_capacity(d.cols.len());
        for (i, &c) in d.cols.iter().enumerate() {
            let ty = if c == usize::MAX {
                None
            } else {
                t.columns.get(c).map(|(_, ty)| ty)
            };
            let opc = d
                .opclasses
                .get(i)
                .cloned()
                .flatten()
                .and_then(|n| opclass_oid_by_name(&n))
                .unwrap_or_else(|| ty.map(default_opclass_oid).unwrap_or(0));
            indclass.push(opc);
            let coll = if ty.is_some_and(|ty| type_collatable(ty)) {
                let named = d
                    .collates
                    .get(i)
                    .cloned()
                    .flatten()
                    .or_else(|| t.col_collation(c).map(|s| s.to_string()));
                collation_oid(named.as_deref())
            } else {
                0
            };
            indcollation.push(coll);
            let mut opt = 0i64;
            if d.desc.get(i).copied().unwrap_or(false) {
                opt |= 1; // INDOPTION_DESC
            }
            if d.nulls_first.get(i).copied().unwrap_or(false) {
                opt |= 2; // INDOPTION_NULLS_FIRST
            }
            indoption.push(opt);
        }
        let indisclustered = db.cluster_marks.get(&d.table).is_some_and(|m| m == &d.name);
        let indisvalid = index_is_valid(db, snap, own, session, &defs, d);
        let indisreplident = matches!(
            &t.replica_identity,
            crate::storage::ReplicaIdentity::Index(n) if n == &d.name
        );
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(oids.get(&d.name).copied().unwrap_or(0)),
                Value::Int(t.oid as i64),
                Value::Int((d.cols.len() + d.include_cols.len()) as i64),
                Value::Int(d.cols.len() as i64),
                Value::Bool(d.unique),
                Value::Bool(d.nulls_not_distinct),
                Value::Bool(indisprimary),
                Value::Bool(d.without_overlaps || d.exclusion),
                Value::Bool(match excl_deferrable {
                    Some(df) => !df,
                    None => !(d.unique && deferrable),
                }),
                Value::Bool(indisclustered),
                Value::Bool(indisvalid),
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(indisreplident),
                vec_text(&indkey),
                vec_text(&indcollation),
                vec_text(&indclass),
                vec_text(&indoption),
                Value::Null,
                match &d.predicate {
                    Some(p) => Value::text(p.clone()),
                    None => Value::Null,
                },
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

/// v2.62: ruleutils-style deparse of a stored index expression /
/// predicate source (PG19 ruleutils.c get_rule_expr, non-pretty).
/// The stored source text is parsed back to an AST and re-rendered
/// with PG's parenthesization: casts render `(arg)::type`,
/// CollateExpr renders `(arg COLLATE "name")`, operator expressions
/// self-parenthesize, and a string literal compared against a
/// text-typed side renders with a `::text` suffix (get_const_expr).
/// `coltypes` (the indexed table's columns) lets an identity cast
/// (e.g. `c2::text` after c2 was altered TO text — PG recreates the
/// index without the cast) drop out. Returns None when the source
/// does not parse or hits an unhandled node shape; callers then
/// fall back to the stored source text.
fn deparse_index_expr(e: &Expr, coltypes: &[(String, ColType)]) -> Option<String> {
    fn lit_text(l: &Literal) -> Option<String> {
        Some(match l {
            Literal::Int(i) => i.to_string(),
            Literal::BigInt(i) => i.to_string(),
            Literal::SmallInt(i) => i.to_string(),
            Literal::Text(s) => format!("'{}'", s.replace('\'', "''")),
            Literal::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Literal::Float(f) => {
                if f.fract() == 0.0 && f.is_finite() && f.abs() < 1e15 {
                    format!("{:.1}", f)
                } else {
                    format!("{}", f)
                }
            }
            Literal::Decimal(s) => s.clone(),
            _ => return None,
        })
    }
    fn is_text_side(e: &Expr, coltypes: &[(String, ColType)]) -> bool {
        match e {
            Expr::Cast { to, .. } => matches!(to, ColType::Text | ColType::Varchar(_)),
            Expr::CastNamed { name, .. } => {
                name.eq_ignore_ascii_case("text") || name.eq_ignore_ascii_case("varchar")
            }
            Expr::Collate { expr, .. } => is_text_side(expr, coltypes),
            Expr::Column { name, .. } => coltypes
                .iter()
                .find(|(n, _)| n == name)
                .is_some_and(|(_, t)| matches!(t, ColType::Text | ColType::Varchar(_))),
            _ => false,
        }
    }
    fn dep(e: &Expr, coltypes: &[(String, ColType)]) -> Option<String> {
        Some(match e {
            Expr::Column { name, .. } => name.clone(),
            Expr::Literal(l) => lit_text(l)?,
            Expr::Cast { expr, to, .. } => {
                // Identity cast on a column already of the target
                // type: PG's recreated index drops it.
                if let Expr::Column { name, .. } = &**expr {
                    if coltypes
                        .iter()
                        .find(|(n, _)| n == name)
                        .is_some_and(|(_, t)| t == to)
                    {
                        return dep(expr, coltypes);
                    }
                }
                let inner = dep(expr, coltypes)?;
                if matches!(&**expr, Expr::Func { .. }) {
                    format!("{}::{}", inner, to.sql_name())
                } else {
                    format!("({})::{}", inner, to.sql_name())
                }
            }
            Expr::CastNamed { expr, name } => {
                if let Expr::Column { name: cn, .. } = &**expr {
                    if coltypes
                        .iter()
                        .find(|(n, _)| n == cn)
                        .is_some_and(|(_, t)| t.sql_name() == name.to_lowercase())
                    {
                        return dep(expr, coltypes);
                    }
                }
                let inner = dep(expr, coltypes)?;
                if matches!(&**expr, Expr::Func { .. }) {
                    format!("{}::{}", inner, name.to_lowercase())
                } else {
                    format!("({})::{}", inner, name.to_lowercase())
                }
            }
            Expr::Collate { expr, name } => {
                format!("({} COLLATE \"{}\")", dep(expr, coltypes)?, name)
            }
            Expr::Arith { op, left, right } => {
                let sym = match op {
                    ArithOp::Add => "+",
                    ArithOp::Sub => "-",
                    ArithOp::Mul => "*",
                    ArithOp::Div => "/",
                    ArithOp::Mod => "%",
                    ArithOp::Pow => "^",
                    ArithOp::BitAnd => "&",
                    ArithOp::BitOr => "|",
                    ArithOp::BitXor => "#",
                    ArithOp::Shl => "<<",
                    ArithOp::Shr => ">>",
                };
                format!(
                    "({} {} {})",
                    dep(left, coltypes)?,
                    sym,
                    dep(right, coltypes)?
                )
            }
            Expr::Cmp { op, left, right } => {
                let sym = match op {
                    CmpOp::Eq => "=",
                    CmpOp::Ne => "<>",
                    CmpOp::Lt => "<",
                    CmpOp::Le => "<=",
                    CmpOp::Gt => ">",
                    CmpOp::Ge => ">=",
                    CmpOp::ImageEq => "*=",
                };
                // get_const_expr: a bare string literal compared
                // against a text-typed side renders as 'x'::text.
                let side = |e: &Expr, other: &Expr| -> Option<String> {
                    if let Expr::Literal(Literal::Text(s)) = e {
                        if is_text_side(other, coltypes) {
                            return Some(format!("'{}'::text", s.replace('\'', "''")));
                        }
                    }
                    dep(e, coltypes)
                };
                format!("({} {} {})", side(left, right)?, sym, side(right, left)?)
            }
            Expr::Concat(l, r) => {
                format!("({} || {})", dep(l, coltypes)?, dep(r, coltypes)?)
            }
            Expr::Func { name, args } => {
                let mut parts = Vec::with_capacity(args.len());
                for a in args {
                    parts.push(dep(a, coltypes)?);
                }
                format!("{}({})", name, parts.join(", "))
            }
            Expr::Neg(inner) => format!("(-{})", dep(inner, coltypes)?),
            Expr::And(l, r) => {
                format!("({} AND {})", dep(l, coltypes)?, dep(r, coltypes)?)
            }
            Expr::Or(l, r) => {
                format!("({} OR {})", dep(l, coltypes)?, dep(r, coltypes)?)
            }
            Expr::Not(inner) => format!("(NOT {})", dep(inner, coltypes)?),
            Expr::IsNull { expr, neg } => {
                format!(
                    "{} IS {}NULL",
                    dep(expr, coltypes)?,
                    if *neg { "NOT " } else { "" }
                )
            }
            _ => return None,
        })
    }
    dep(e, coltypes)
}

/// v2.29: pg_get_indexdef rendering (PG19 ruleutils.c
/// pg_get_indexdef_worker, non-pretty): one key element's text.
#[allow(dead_code)]
pub(crate) fn index_elem_text(d: &IndexDef, i: usize) -> String {
    index_elem_text_typed(d, i, &[])
}

pub(crate) fn index_elem_text_typed(
    d: &IndexDef,
    i: usize,
    coltypes: &[(String, ColType)],
) -> String {
    let mut s = if let Some(e) = d.exprs.get(i).cloned().flatten() {
        // v2.62: deparse like ruleutils. A top-level COLLATE in the
        // stored source is the element's indcollation in PG's tree:
        // the worker prints the deparsed inner expression in parens
        // and appends ` COLLATE "name"` itself.
        match crate::sql::parse_expr_str(&e).ok().and_then(|ast| {
            if let Expr::Collate { expr, name } = &ast {
                deparse_index_expr(expr, coltypes).map(|inner| {
                    let wrapped = if matches!(&**expr, Expr::Func { .. }) {
                        inner.clone()
                    } else {
                        format!("({})", inner)
                    };
                    format!("{} COLLATE \"{}\"", wrapped, name)
                })
            } else {
                deparse_index_expr(&ast, coltypes).map(|inner| {
                    let wrapped = if matches!(ast, Expr::Func { .. }) {
                        inner
                    } else {
                        format!("({})", inner)
                    };
                    // The element collation may ride in
                    // IndexDef.collates instead of the source.
                    match d.collates.get(i).cloned().flatten() {
                        Some(c) => format!("{} COLLATE \"{}\"", wrapped, c),
                        None => wrapped,
                    }
                })
            }
        }) {
            Some(t) => t,
            None => format!("({})", e),
        }
    } else {
        d.col_names.get(i).cloned().unwrap_or_default()
    };
    if let Some(oc) = d.opclasses.get(i).cloned().flatten() {
        s.push(' ');
        s.push_str(&oc);
    }
    if d.desc.get(i).copied().unwrap_or(false) {
        s.push_str(" DESC");
        // PG prints NULLS LAST for DESC only when it is the
        // non-default placement.
        if !d.nulls_first.get(i).copied().unwrap_or(true) {
            s.push_str(" NULLS LAST");
        }
    } else if d.nulls_first.get(i).copied().unwrap_or(false) {
        s.push_str(" NULLS FIRST");
    }
    s
}

/// v2.29: full CREATE INDEX text for one index definition (the
/// pg_get_indexdef / pg_indexes.indexdef rendering). `partitioned`
/// is whether the indexed table is a partitioned parent (PG renders
/// ON ONLY for partitioned indexes).
#[allow(dead_code)]
pub(crate) fn indexdef_text(d: &IndexDef, partitioned: bool) -> String {
    indexdef_text_typed(d, partitioned, &[])
}

pub(crate) fn indexdef_text_typed(
    d: &IndexDef,
    partitioned: bool,
    coltypes: &[(String, ColType)],
) -> String {
    let mut s = String::from("CREATE ");
    if d.unique {
        s.push_str("UNIQUE ");
    }
    s.push_str("INDEX ");
    s.push_str(d.name.rsplit('.').next().unwrap_or(d.name.as_str()));
    s.push_str(" ON ");
    if partitioned {
        s.push_str("ONLY ");
    }
    s.push_str("public.");
    s.push_str(d.table.rsplit('.').next().unwrap_or(d.table.as_str()));
    if d.without_overlaps || d.gist {
        s.push_str(" USING gist (");
    } else {
        s.push_str(" USING btree (");
    }
    let elems: Vec<String> = (0..d.cols.len())
        .map(|i| index_elem_text_typed(d, i, coltypes))
        .collect();
    s.push_str(&elems.join(", "));
    s.push(')');
    // v2.62: PG19 pg_get_indexdef_worker prints NULLS NOT DISTINCT
    // right after the key list (before INCLUDE / WHERE).
    if d.unique && d.nulls_not_distinct {
        s.push_str(" NULLS NOT DISTINCT");
    }
    if !d.include_names.is_empty() {
        s.push_str(" INCLUDE (");
        s.push_str(&d.include_names.join(", "));
        s.push(')');
    }
    if let Some(p) = &d.predicate {
        s.push_str(" WHERE ");
        // v2.62: deparse the predicate like ruleutils; fall back
        // to the stored source when it does not deparse.
        let rendered = crate::sql::parse_expr_str(p)
            .ok()
            .and_then(|ast| deparse_index_expr(&ast, coltypes));
        s.push_str(rendered.as_deref().unwrap_or(p));
    }
    s
}

pub(crate) fn pg_indexes_schema() -> Vec<QCol> {
    [
        ("schemaname", ColType::Text),
        ("tablename", ColType::Text),
        ("indexname", ColType::Text),
        ("tablespace", ColType::Text),
        ("indexdef", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_indexes".to_string(),
        name: n.to_string(),
        ty,
        hidden: false,
        src_ord: 0,
    })
    .collect()
}

pub(crate) fn pg_indexes_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_indexes_schema();
    let defs = visible_index_defs(db, snap, own, session);
    let mut rows = Vec::new();
    for d in &defs {
        let Some(t) = db.find_table(&d.table, snap, &[own], session) else {
            continue;
        };
        // PG's view filters C.relkind IN ('r','m','p'): indexes on
        // toast tables and other exotic parents stay out.
        if t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
            // partitioned parent: included ('p')
        } else if d.table.starts_with("pg_toast.") {
            continue;
        }
        let partitioned = t.partition.as_ref().is_some_and(|p| p.is_partitioned);
        rows.push(QRow {
            cells: Row::new(vec![
                Value::text("public"),
                Value::text(d.table.rsplit('.').next().unwrap_or(d.table.as_str())),
                Value::text(d.name.rsplit('.').next().unwrap_or(d.name.as_str())),
                // reltablespace 0 in this engine -> LEFT JOIN miss.
                Value::Null,
                Value::text(indexdef_text_typed(d, partitioned, &t.columns)),
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}
// ---------------------------------------------------------------------------
// v0.96: pg_inherits (virtual). A real table by the same name takes
// precedence, like pg_class. Exposes inhrelid (child table OID),
// inhparent (parent table OID), and inhseqno (1-based position of the
// parent link in the child's INHERITS list) — the PostgreSQL 19
// inheritance catalog. Covers both permanent tables and the current
// session's temp tables, like the real catalog.
// ---------------------------------------------------------------------------

pub(crate) fn pg_inherits_schema() -> Vec<QCol> {
    vec![
        qcol("pg_inherits", "inhrelid", ColType::Int),
        qcol("pg_inherits", "inhparent", ColType::Int),
        qcol("pg_inherits", "inhseqno", ColType::Int),
    ]
}

pub(crate) fn pg_inherits_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_inherits_schema();
    let mut rows = Vec::new();
    // Permanent tables, then this session's temp tables, each in name
    // order for deterministic output.
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    if let Some(tmps) = db.temp_tables.get(&session) {
        let mut tnames: Vec<&String> = tmps.keys().collect();
        tnames.sort();
        names.extend(tnames);
    }
    for name in names {
        let Some(t) = db.find_table(name, snap, &[own], session) else {
            continue;
        };
        if t.inherits.is_empty() {
            continue;
        }
        let child_oid = t.oid as i64;
        for (i, parent_name) in t.inherits.iter().enumerate() {
            // The parent is always visible when the child is (a
            // permanent child cannot inherit from a temp parent, and a
            // temp parent lives in this session).
            let parent_oid = db
                .find_table(parent_name, snap, &[own], session)
                .map(|p| p.oid as i64)
                .unwrap_or(0);
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int(child_oid),
                    Value::Int(parent_oid),
                    Value::Int((i + 1) as i64),
                ]),
                prov: Vec::new(),
            });
        }
    }
    // v2.29: index partition links (child index -> parent index)
    // under the shared synthetic index OIDs.
    {
        let defs = visible_index_defs(db, snap, own, session);
        let oids = index_oid_map_from(db, &defs);
        for d in &defs {
            if let Some(parent) = &d.parent_index {
                if let (Some(&child_oid), Some(&parent_oid)) = (oids.get(&d.name), oids.get(parent))
                {
                    rows.push(QRow {
                        cells: Row::new(vec![
                            Value::Int(child_oid),
                            Value::Int(parent_oid),
                            Value::Int(1),
                        ]),
                        prov: Vec::new(),
                    });
                }
            }
        }
    }
    (schema, rows)
}
// ---------------------------------------------------------------------------
// v0.98: pg_sequences (virtual). A real table by the same name takes
// precedence, like pg_class. Exposes PG19's pg_sequences view columns:
// sequencename, sequenceowner, data_type, start_value, min_value,
// max_value, increment_by, cycle, cache_size, last_value.
// v0.99: the column is `cycle` (PG19); the v0.98 `cycle_option` name was
// wrong (that name belongs to information_schema.sequences).
// data_type is the stored sequence type (PG19 seqtypid), not inferred
// from bounds.
// last_value is NULL until the sequence is first called in any session,
// matching pg_sequence_last_value().
// ---------------------------------------------------------------------------

pub(crate) fn pg_sequences_schema() -> Vec<QCol> {
    [
        ("schemaname", ColType::Text),
        ("sequencename", ColType::Text),
        ("sequenceowner", ColType::Text),
        ("data_type", ColType::Text),
        ("start_value", ColType::BigInt),
        ("min_value", ColType::BigInt),
        ("max_value", ColType::BigInt),
        ("increment_by", ColType::BigInt),
        ("cycle", ColType::Bool),
        ("cache_size", ColType::BigInt),
        ("last_value", ColType::BigInt),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_sequences".to_string(),
        name: n.to_string(),
        ty,
        hidden: false,
        src_ord: 0,
    })
    .collect()
}

pub(crate) fn pg_sequences_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_sequences_schema();
    let mut rows = Vec::new();
    let mut names: Vec<&String> = db.sequences.keys().collect();
    names.sort();
    for name in names {
        let Some(s) = db.sequences.get(name).and_then(|vs| {
            vs.iter()
                .find(|s| crate::storage::seq_visible(s, snap, own))
        }) else {
            continue;
        };
        // v0.99: data_type is the stored sequence type (PG19 seqtypid).
        let data_type = s.seq_type.pg_name();
        rows.push(QRow {
            cells: Row::new(vec![
                // v0.98: single-schema engine; PG19's schemaname is
                // always "public" here.
                Value::text("public"),
                Value::text(name.as_str()),
                Value::text(s.owner.as_str()),
                Value::text(data_type),
                Value::BigInt(s.start),
                Value::BigInt(s.min_value),
                Value::BigInt(s.max_value),
                Value::BigInt(s.increment),
                Value::Bool(s.cycle),
                Value::BigInt(s.cache),
                s.current.map(Value::BigInt).unwrap_or(Value::Null),
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

// ---------------------------------------------------------------------------
// v1.95: pg_policies / pg_policy (virtual). One row per policy on a
// live table. `qual` / `with_check` are deparsed with a bounded
// ruleutils-style renderer (policy_expr_text); complex shapes render
// approximately. A real table by the same name takes precedence.
// ---------------------------------------------------------------------------

/// Split a stored relation name into (schema, table) for catalog
/// display: the engine is single-schema, but names may be stored
/// schema-qualified ("sch.tbl").
pub(crate) fn catalog_name_parts(name: &str) -> (String, String) {
    match name.rsplit_once('.') {
        Some((sch, tbl)) => (sch.to_string(), tbl.to_string()),
        None => ("public".to_string(), name.to_string()),
    }
}

/// Bounded PG ruleutils-style rendering of a policy expression.
pub(crate) fn policy_expr_text(e: &Expr) -> String {
    fn lit(l: &Literal) -> String {
        match l {
            Literal::Int(i) => i.to_string(),
            Literal::BigInt(i) => i.to_string(),
            Literal::SmallInt(i) => i.to_string(),
            Literal::Float(f) => format!("{}", f),
            Literal::Real(f) => format!("{}", f),
            Literal::Decimal(s) => s.clone(),
            Literal::Numeric(n) => crate::storage::Value::Numeric(n.clone())
                .to_text()
                .unwrap_or_default(),
            Literal::Text(s) => format!("'{}'", s.replace('\'', "''")),
            Literal::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Literal::Null => "NULL".to_string(),
            other => format!("{:?}", other),
        }
    }
    fn inner(e: &Expr) -> String {
        match e {
            Expr::Column { name, .. } => name.clone(),
            Expr::Literal(l) => lit(l),
            Expr::Param(n) => format!("${}", n),
            Expr::Cmp { op, left, right } => {
                let o = match op {
                    CmpOp::Eq => "=",
                    CmpOp::Ne => "<>",
                    CmpOp::Lt => "<",
                    CmpOp::Le => "<=",
                    CmpOp::Gt => ">",
                    CmpOp::Ge => ">=",
                    CmpOp::ImageEq => "*=",
                };
                format!("({} {} {})", inner(left), o, inner(right))
            }
            Expr::And(a, b) => format!("({} AND {})", inner(a), inner(b)),
            Expr::Or(a, b) => format!("({} OR {})", inner(a), inner(b)),
            Expr::Not(a) => format!("(NOT {})", inner(a)),
            Expr::Arith { op, left, right } => {
                let o = match op {
                    ArithOp::Add => "+",
                    ArithOp::Sub => "-",
                    ArithOp::Mul => "*",
                    ArithOp::Div => "/",
                    ArithOp::Mod => "%",
                    ArithOp::Pow => "^",
                    ArithOp::BitAnd => "&",
                    ArithOp::BitOr => "|",
                    ArithOp::BitXor => "#",
                    ArithOp::Shl => "<<",
                    ArithOp::Shr => ">>",
                };
                format!("({} {} {})", inner(left), o, inner(right))
            }
            Expr::Concat(a, b) => format!("({} || {})", inner(a), inner(b)),
            Expr::IsNull { expr, neg } => {
                format!(
                    "({} IS {}NULL)",
                    inner(expr),
                    if *neg { "NOT " } else { "" }
                )
            }
            Expr::Func { name, args, .. } => {
                // PG prints the SQL value functions without parens,
                // as keywords (uppercase in ruleutils output).
                if args.is_empty()
                    && matches!(
                        name.as_str(),
                        "current_user" | "current_role" | "session_user" | "current_catalog"
                    )
                {
                    name.to_ascii_uppercase()
                } else {
                    let parts: Vec<String> = args.iter().map(inner).collect();
                    format!("{}({})", name, parts.join(", "))
                }
            }
            Expr::Cast { expr, to, .. } => format!("({})::{}", inner(expr), to.sql_name()),
            Expr::CastNamed { expr, name } => format!("({})::{}", inner(expr), name),
            Expr::Between {
                expr,
                low,
                high,
                neg,
            } => format!(
                "({} {}BETWEEN {} AND {})",
                inner(expr),
                if *neg { "NOT " } else { "" },
                inner(low),
                inner(high)
            ),
            Expr::Like {
                expr,
                pattern,
                not,
                ilike,
                ..
            } => format!(
                "({} {} {} {})",
                inner(expr),
                if *not { "NOT" } else { "" },
                if *ilike { "ILIKE" } else { "LIKE" },
                inner(pattern)
            ),
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                let mut s = String::from("(CASE");
                if let Some(o) = operand {
                    s.push(' ');
                    s.push_str(&inner(o));
                }
                for (w, r) in whens {
                    s.push_str(&format!(" WHEN {} THEN {}", inner(w), inner(r)));
                }
                if let Some(el) = else_ {
                    s.push_str(&format!(" ELSE {}", inner(el)));
                }
                s.push_str(" END)");
                s
            }
            // v2.63: scalar subquery — deparse the SELECT instead of
            // falling back to the AST Debug dump (which is what
            // pg_policies.qual / pg_get_expr(polqual) returned for any
            // policy whose qual contains a subquery, e.g. the
            // rowsecurity document policy). Columns are qualified
            // with the subquery's single FROM table, as ruleutils
            // qualifies every Var with its RTE name.
            Expr::ScalarSub(s) => format!("({})", select_text(s)),
            Expr::Exists { sub, neg } => {
                format!(
                    "({}EXISTS ({}))",
                    if *neg { "NOT " } else { "" },
                    select_text(sub)
                )
            }
            Expr::InSub { expr, sub, neg } => format!(
                "({} {}IN ({}))",
                inner(expr),
                if *neg { "NOT " } else { "" },
                select_text(sub)
            ),
            other => format!("{:?}", other),
        }
    }
    fn select_text(s: &crate::sql::SelectStmt) -> String {
        let single_table: Option<String> = match s.from.as_slice() {
            [crate::sql::FromItem::Table { name, alias, .. }] => Some(
                alias
                    .clone()
                    .unwrap_or_else(|| name.rsplit('.').next().unwrap_or(name).to_string()),
            ),
            _ => None,
        };
        fn qual_col(e: &Expr, tbl: &Option<String>) -> String {
            match e {
                Expr::Column { table, name } => match table {
                    Some(t) => format!("{}.{}", t, name),
                    None => match tbl {
                        Some(t) => format!("{}.{}", t, name),
                        None => name.clone(),
                    },
                },
                Expr::Cmp { op, left, right } => {
                    let o = match op {
                        CmpOp::Eq => "=",
                        CmpOp::Ne => "<>",
                        CmpOp::Lt => "<",
                        CmpOp::Le => "<=",
                        CmpOp::Gt => ">",
                        CmpOp::Ge => ">=",
                        CmpOp::ImageEq => "*=",
                    };
                    format!("({} {} {})", qual_col(left, tbl), o, qual_col(right, tbl))
                }
                Expr::And(a, b) => {
                    format!("({} AND {})", qual_col(a, tbl), qual_col(b, tbl))
                }
                Expr::Or(a, b) => {
                    format!("({} OR {})", qual_col(a, tbl), qual_col(b, tbl))
                }
                _ => policy_expr_text(e),
            }
        }
        let mut out = String::from("SELECT ");
        if s.distinct {
            out.push_str("DISTINCT ");
        }
        let items: Vec<String> = s
            .items
            .iter()
            .map(|it| match it {
                crate::sql::SelectItem::All => "*".to_string(),
                crate::sql::SelectItem::AllOf(q) => format!("{}.*", q),
                crate::sql::SelectItem::Expr { expr, alias } => {
                    let base = qual_col(expr, &single_table);
                    match alias {
                        Some(a) => format!("{} AS {}", base, a),
                        None => base,
                    }
                }
                _ => "*".to_string(),
            })
            .collect();
        out.push_str(&items.join(", "));
        if !s.from.is_empty() {
            let froms: Vec<String> = s
                .from
                .iter()
                .map(|f| match f {
                    crate::sql::FromItem::Table { name, alias, .. } => {
                        let bare = name.rsplit('.').next().unwrap_or(name);
                        match alias {
                            Some(a) if a != bare => format!("{} {}", bare, a),
                            _ => bare.to_string(),
                        }
                    }
                    crate::sql::FromItem::Derived { sub, alias, .. } => {
                        format!("({}) {}", select_text(sub), alias)
                    }
                    _ => "?".to_string(),
                })
                .collect();
            out.push_str(" FROM ");
            out.push_str(&froms.join(", "));
        }
        if let Some(w) = &s.where_ {
            out.push_str(" WHERE ");
            out.push_str(&qual_col(w, &single_table));
        }
        out
    }
    inner(e)
}

pub(crate) fn pg_policies_schema() -> Vec<QCol> {
    [
        ("schemaname", ColType::Text),
        ("tablename", ColType::Text),
        ("policyname", ColType::Text),
        ("permissive", ColType::Text),
        ("roles", ColType::Array(ArrayElem::Text)),
        ("cmd", ColType::Text),
        ("qual", ColType::Text),
        ("with_check", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_policies", n, ty))
    .collect()
}

pub(crate) fn pg_policy_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("polname", ColType::Text),
        ("polrelid", ColType::Int),
        ("polcmd", ColType::SingleChar),
        ("polpermissive", ColType::Bool),
        ("polroles", ColType::Array(ArrayElem::Int)),
        ("polqual", ColType::Text),
        ("polwithcheck", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_policy", n, ty))
    .collect()
}

/// (table name, table, policy) triples over all live tables, sorted
/// by (table, policy) for deterministic output.
fn all_policies(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> Vec<(String, Table, crate::sql::PolicyDef)> {
    let mut out = Vec::new();
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    for name in names {
        let Some(t) = db.find_table(name, snap, &[own], session) else {
            continue;
        };
        for p in &t.policies {
            out.push((name.clone(), t.clone(), p.clone()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.name.cmp(&b.2.name)));
    out
}

fn text_array(items: Vec<String>) -> Value {
    let n = items.len() as i32;
    Value::Array(Box::new(ArrayVal {
        elem: ArrayElem::Text,
        dims: vec![n],
        lower: vec![1],
        elems: items.into_iter().map(Value::text).collect(),
    }))
}

fn int_array(items: Vec<i64>) -> Value {
    let n = items.len() as i32;
    Value::Array(Box::new(ArrayVal {
        elem: ArrayElem::Int,
        dims: vec![n],
        lower: vec![1],
        elems: items.into_iter().map(Value::Int).collect(),
    }))
}

pub(crate) fn pg_policies_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_policies_schema();
    let mut rows = Vec::new();
    for (tname, _t, p) in all_policies(db, snap, own, session) {
        let (sch, tbl) = catalog_name_parts(&tname);
        let roles: Vec<String> = if p.roles.is_empty() {
            vec!["public".to_string()]
        } else {
            p.roles.clone()
        };
        rows.push(QRow {
            cells: Row::new(vec![
                Value::text(sch.as_str()),
                Value::text(tbl.as_str()),
                Value::text(p.name.as_str()),
                Value::text(if p.permissive {
                    "PERMISSIVE"
                } else {
                    "RESTRICTIVE"
                }),
                text_array(roles),
                Value::text(p.cmd.name()),
                p.using_expr
                    .as_ref()
                    .map(|e| Value::text(policy_expr_text(e)))
                    .unwrap_or(Value::Null),
                p.check_expr
                    .as_ref()
                    .map(|e| Value::text(policy_expr_text(e)))
                    .unwrap_or(Value::Null),
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

pub(crate) fn pg_policy_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_policy_schema();
    let mut rows = Vec::new();
    for (tname, t, p) in all_policies(db, snap, own, session) {
        let polroles: Vec<i64> = if p.roles.is_empty() {
            vec![0]
        } else {
            p.roles.iter().map(|r| name_oid(r) as i64).collect()
        };
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(name_oid(&format!("{}.{}", tname, p.name)) as i64),
                Value::text(p.name.as_str()),
                Value::Int(t.oid as i64),
                Value::SingleChar(p.cmd.chr() as u8),
                Value::Bool(p.permissive),
                int_array(polroles),
                p.using_expr
                    .as_ref()
                    .map(|e| Value::text(policy_expr_text(e)))
                    .unwrap_or(Value::Null),
                p.check_expr
                    .as_ref()
                    .map(|e| Value::text(policy_expr_text(e)))
                    .unwrap_or(Value::Null),
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}
// ---------------------------------------------------------------------------
// v2.47: pg_depend / pg_shdepend (virtual) — the POLICY dependency
// edges only (PG19 commands/policy.c): a policy depends on its table
// with DEPENDENCY_AUTO ('a', pg_depend), on every relation its
// USING / WITH CHECK expressions reference with DEPENDENCY_NORMAL
// ('n', pg_depend — relations found by the stored-qual FROM/JOIN
// scanner, the same bounded model as the DROP dependency checks;
// column-level refobjsubid edges are not materialized), and on each
// role in its TO list with SHARED_DEPENDENCY_POLICY ('r',
// pg_shdepend; PUBLIC records no dependency). Other object kinds'
// dependency edges are not materialized — the engine does not keep
// a general dependency graph (see the v2.37 census hold).
// ---------------------------------------------------------------------------

pub(crate) fn pg_depend_schema() -> Vec<QCol> {
    [
        ("classid", ColType::Int),
        ("objid", ColType::Int),
        ("objsubid", ColType::Int),
        ("refclassid", ColType::Int),
        ("refobjid", ColType::Int),
        ("refobjsubid", ColType::Int),
        ("deptype", ColType::SingleChar),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_depend", n, ty))
    .collect()
}

const PG_CLASS_OID: i64 = 1259;
const PG_AUTHID_OID: i64 = 1260;
const PG_POLICY_OID: i64 = 3256;

/// v2.47: resolve a table OID back to its bare table name (any
/// visible version), for cursor tableoid capture. Temp tables live
/// in the per-session map; their OIDs come from the same global
/// allocator, so the OID match is exact there too.
pub(crate) fn table_name_by_oid(db: &Database, oid: u32) -> Option<String> {
    if let Some(n) = db
        .tables
        .iter()
        .find(|(_, vs)| vs.iter().any(|t| t.oid == oid))
        .map(|(n, _)| n.clone())
    {
        return Some(n);
    }
    for m in db.temp_tables.values() {
        if let Some(n) = m.iter().find(|(_, t)| t.oid == oid).map(|(n, _)| n.clone()) {
            return Some(n);
        }
    }
    None
}

pub(crate) fn pg_depend_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_depend_schema();
    let mut rows = Vec::new();
    // All live table names (for expression-reference resolution).
    let mut tnames: Vec<&String> = db.tables.keys().collect();
    tnames.sort();
    for (tname, t, p) in all_policies(db, snap, own, session) {
        let pol_oid = name_oid(&format!("{}.{}", tname, p.name)) as i64;
        let mut push = |refobjid: i64, deptype: u8| {
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int(PG_POLICY_OID),
                    Value::Int(pol_oid),
                    Value::Int(0),
                    Value::Int(PG_CLASS_OID),
                    Value::Int(refobjid),
                    Value::Int(0),
                    Value::SingleChar(deptype),
                ]),
                prov: Vec::new(),
            });
        };
        // The policy's own table: DEPENDENCY_AUTO.
        push(t.oid as i64, b'a');
        // Relations referenced by the policy expressions:
        // DEPENDENCY_NORMAL, one row per referenced relation.
        let mut refs: Vec<i64> = Vec::new();
        for sql in [&p.using_sql, &p.check_sql].into_iter().flatten() {
            for other in &tnames {
                if **other == tname {
                    continue;
                }
                let bare = other.rsplit('.').next().unwrap_or(other);
                if super::rls::qual_references_rel(sql, bare) {
                    if let Some(ot) = db.find_table(other, snap, &[own], session) {
                        if !refs.contains(&(ot.oid as i64)) {
                            refs.push(ot.oid as i64);
                        }
                    }
                }
            }
        }
        for r in refs {
            push(r, b'n');
        }
    }
    (schema, rows)
}

/// v2.47: pg_shdepend rows for policy -> role shared dependencies
/// (SHARED_DEPENDENCY_POLICY, 'r'), appended by pg_shdepend_scan.
/// PUBLIC policies (empty role list) record no dependency (PG19).
pub(crate) fn pg_shdepend_policy_rows(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> Vec<QRow> {
    let mut rows = Vec::new();
    for (tname, _t, p) in all_policies(db, snap, own, session) {
        let pol_oid = name_oid(&format!("{}.{}", tname, p.name)) as i64;
        let mut seen: Vec<&str> = Vec::new();
        for r in &p.roles {
            if seen.contains(&r.as_str()) {
                continue;
            }
            seen.push(r.as_str());
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int(0),
                    Value::Int(PG_POLICY_OID),
                    Value::Int(pol_oid),
                    Value::Int(0),
                    Value::Int(PG_AUTHID_OID),
                    Value::Int(crate::exec::role_oid(r) as i64),
                    Value::SingleChar(b'r'),
                ]),
                prov: Vec::new(),
            });
        }
    }
    rows
}

// ---------------------------------------------------------------------------
// v0.11: role catalogs (virtual). A real table by the same name takes
// precedence, like pg_stats. `pg_authid` masks password verifiers from
// non-superusers, like PostgreSQL.
// ---------------------------------------------------------------------------

pub(crate) fn qcol(qual: &str, name: &str, ty: ColType) -> QCol {
    QCol {
        qual: qual.to_string(),
        name: name.to_string(),
        ty,
        hidden: false,
        src_ord: 0,
    }
}

pub(crate) fn pg_authid_schema() -> Vec<QCol> {
    vec![
        qcol("pg_authid", "rolname", ColType::Text),
        qcol("pg_authid", "rolsuper", ColType::Bool),
        qcol("pg_authid", "rolinherit", ColType::Bool),
        qcol("pg_authid", "rolcreaterole", ColType::Bool),
        qcol("pg_authid", "rolcreatedb", ColType::Bool),
        qcol("pg_authid", "rolcanlogin", ColType::Bool),
        qcol("pg_authid", "rolconnlimit", ColType::Int),
        qcol("pg_authid", "rolpassword", ColType::Text),
        qcol("pg_authid", "rolvaliduntil", ColType::Timestamp),
        // v1.95: rolbypassrls (appended to the bounded subset).
        qcol("pg_authid", "rolbypassrls", ColType::Bool),
        // v1.96 finishing pass: rolreplication (appended likewise).
        qcol("pg_authid", "rolreplication", ColType::Bool),
        // v2.47: oid (PG19 has it first; appended per the bounded-
        // subset convention — the pg_shdepend dependency queries
        // select it by name).
        qcol("pg_authid", "oid", ColType::Int),
    ]
}

pub(crate) fn pg_roles_schema() -> Vec<QCol> {
    vec![
        qcol("pg_roles", "rolname", ColType::Text),
        qcol("pg_roles", "rolsuper", ColType::Bool),
        qcol("pg_roles", "rolinherit", ColType::Bool),
        qcol("pg_roles", "rolcreaterole", ColType::Bool),
        qcol("pg_roles", "rolcreatedb", ColType::Bool),
        qcol("pg_roles", "rolcanlogin", ColType::Bool),
        qcol("pg_roles", "rolconnlimit", ColType::Int),
        qcol("pg_roles", "rolvaliduntil", ColType::Timestamp),
        // v1.95: rolbypassrls (appended to the bounded subset).
        qcol("pg_roles", "rolbypassrls", ColType::Bool),
        // v1.96 finishing pass: rolreplication (appended likewise).
        qcol("pg_roles", "rolreplication", ColType::Bool),
        // v1.96: oid is PG19 pg_roles' last column.
        qcol("pg_roles", "oid", ColType::Int),
    ]
}

pub(crate) fn pg_user_schema() -> Vec<QCol> {
    vec![
        qcol("pg_user", "usename", ColType::Text),
        qcol("pg_user", "usesysid", ColType::Int),
        qcol("pg_user", "usecreatedb", ColType::Bool),
        qcol("pg_user", "usesuper", ColType::Bool),
        qcol("pg_user", "usecatupd", ColType::Bool),
        qcol("pg_user", "passwd", ColType::Text),
        qcol("pg_user", "valuntil", ColType::Timestamp),
        qcol("pg_user", "useconfig", ColType::Text), // text[] has no ColType; always NULL
    ]
}

/// Rows for pg_auth_members: one row per live membership edge whose
/// group role still exists. Oids are deterministic FNV-1a stand-ins
/// (see name_oid); admin_option is always false (WITH ADMIN OPTION is
/// parsed but not tracked).
pub(crate) fn pg_auth_members_rows(db: &Database, snap: &Snapshot, own: u64) -> Vec<QRow> {
    let mut names: Vec<&String> = db.roles.keys().collect();
    names.sort();
    let mut rows = Vec::new();
    for member_name in names {
        let Some(r) = db.roles[member_name]
            .iter()
            .find(|r| crate::storage::role_visible(r, snap, own))
        else {
            continue;
        };
        for m in &r.memberships {
            // Skip edges whose group role is gone (DROP ROLE cleans these
            // up; this is belt-and-braces for concurrent snapshots).
            if db.find_role(&m.role, snap, own).is_none() {
                continue;
            }
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int(role_oid_pub(&m.role) as i64),
                    Value::Int(role_oid_pub(member_name) as i64),
                    // v1.96: the bootstrap grantor must read as OID
                    // 10 (role_oid special-cases "postgres"), or
                    // `grantor = 10` comparisons miss every
                    // superuser-granted membership.
                    Value::Int(role_oid_pub(&m.grantor) as i64),
                    // v1.96: real membership options (PG19 columns
                    // admin_option, inherit_option, set_option).
                    Value::Bool(m.admin),
                    Value::Bool(m.inherit),
                    Value::Bool(m.set),
                ]),
                prov: Vec::new(),
            });
        }
    }
    rows
}

/// Rows for pg_authid / pg_roles / pg_user. `kind` selects the column
/// layout. Roles are snapshot-filtered like every other catalog.
pub(crate) fn pg_auth_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    role: &str,
    kind: &str,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = match kind {
        "pg_roles" => pg_roles_schema(),
        "pg_user" => pg_user_schema(),
        "pg_auth_members" => pg_auth_members_schema(),
        _ => pg_authid_schema(),
    };
    if kind == "pg_auth_members" {
        return (schema, pg_auth_members_rows(db, snap, own));
    }
    let viewer_super = crate::storage::is_superuser_snap(db, role, snap, own);
    let mut names: Vec<&String> = db.roles.keys().collect();
    names.sort();
    let mut rows = Vec::new();
    for rn in names {
        let Some(r) = db.roles[rn]
            .iter()
            .find(|r| crate::storage::role_visible(r, snap, own))
        else {
            continue;
        };
        let valid_until = match &r.valid_until {
            None => Value::Null,
            Some(vu) => match crate::datetime::parse_timestamp(vu) {
                Ok(t) => Value::Timestamp(t),
                Err(_) => Value::Null,
            },
        };
        let passwd = match &r.password {
            None => Value::Null,
            Some(v) => {
                if viewer_super {
                    Value::text(v.encode())
                } else {
                    Value::text("********")
                }
            }
        };
        let cells = match kind {
            "pg_roles" => vec![
                Value::text(r.name.as_str()),
                Value::Bool(r.superuser),
                Value::Bool(r.inherit),
                Value::Bool(r.createrole),
                Value::Bool(r.createdb),
                Value::Bool(r.can_login),
                Value::Int(r.connlimit as i64),
                valid_until.clone(),
                Value::Bool(r.bypassrls),
                Value::Bool(r.replication),
                // v1.96: oid (matches privfuncs::role_oid).
                Value::Int(crate::exec::role_oid(&r.name) as i64),
            ],
            "pg_user" => vec![
                Value::text(r.name.as_str()),
                // No stable oids in rustgres; hash the name for a
                // deterministic stand-in.
                Value::Int(name_oid(&r.name) as i64),
                Value::Bool(false),
                Value::Bool(r.superuser),
                Value::Bool(false),
                passwd,
                valid_until.clone(),
                Value::Null,
            ],
            _ => vec![
                Value::text(r.name.as_str()),
                Value::Bool(r.superuser),
                Value::Bool(r.inherit),
                Value::Bool(r.createrole),
                Value::Bool(r.createdb),
                Value::Bool(r.can_login),
                Value::Int(r.connlimit as i64),
                passwd,
                valid_until,
                Value::Bool(r.bypassrls),
                Value::Bool(r.replication),
                // v2.47: oid (matches pg_roles / privfuncs::role_oid).
                Value::Int(crate::exec::role_oid(&r.name) as i64),
            ],
        };
        rows.push(QRow {
            cells: Row::new(cells),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

pub(crate) fn pg_auth_members_schema() -> Vec<QCol> {
    vec![
        qcol("pg_auth_members", "roleid", ColType::Int),
        qcol("pg_auth_members", "member", ColType::Int),
        qcol("pg_auth_members", "grantor", ColType::Int),
        qcol("pg_auth_members", "admin_option", ColType::Bool),
        // v1.96: PG19 added inherit_option / set_option.
        qcol("pg_auth_members", "inherit_option", ColType::Bool),
        qcol("pg_auth_members", "set_option", ColType::Bool),
    ]
}

/// Estimated row count for the planner over virtual role catalogs.
pub(crate) fn virtual_role_catalog_rows(
    db: &Database,
    name: &str,
    snap: &Snapshot,
    own: u64,
) -> u64 {
    if name == "pg_auth_members" {
        let mut n = 0u64;
        for vs in db.roles.values() {
            if let Some(r) = vs
                .iter()
                .find(|r| crate::storage::role_visible(r, snap, own))
            {
                n += r.memberships.len() as u64;
            }
        }
        return n;
    }
    db.roles.len() as u64
}

// ---------------------------------------------------------------------------
// v0.13: pg_replication_slots (virtual). Mirrors PostgreSQL's view over the
// live slot map: slot_name, plugin, slot_type, active, restart_lsn,
// confirmed_flush_lsn. LSNs render in PostgreSQL's `pg_lsn` text form.
// A real table by the same name takes precedence, like the other virtual
// catalogs.
// ---------------------------------------------------------------------------

pub(crate) fn pg_replication_slots_schema() -> Vec<QCol> {
    vec![
        qcol("pg_replication_slots", "slot_name", ColType::Text),
        qcol("pg_replication_slots", "plugin", ColType::Text),
        qcol("pg_replication_slots", "slot_type", ColType::Text),
        qcol("pg_replication_slots", "active", ColType::Bool),
        qcol("pg_replication_slots", "restart_lsn", ColType::Text),
        qcol("pg_replication_slots", "confirmed_flush_lsn", ColType::Text),
    ]
}

pub(crate) fn pg_replication_slots_rows(eng: &Engine) -> Vec<QRow> {
    let mut names: Vec<&String> = eng.repl_slots.keys().collect();
    names.sort();
    names
        .into_iter()
        .map(|n| {
            let s = &eng.repl_slots[n];
            QRow {
                cells: Row::new(vec![
                    Value::text(s.name.as_str()),
                    Value::text(s.plugin.as_str()),
                    Value::text(s.slot_type.as_str()),
                    Value::Bool(s.active),
                    Value::text(crate::repl::format_lsn(s.restart_lsn)),
                    Value::text(crate::repl::format_lsn(s.confirmed_flush_lsn)),
                ]),
                prov: Vec::new(),
            }
        })
        .collect()
}

/// Deterministic stand-in oid for pg_user.usesysid (FNV-1a of the name).
pub(crate) fn name_oid(name: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

// ---------------------------------------------------------------------------
// v0.6 query engine
// ---------------------------------------------------------------------------

/// One column of a query's working schema: qualifier (table alias, or the
/// table name when there is no alias; "" for no-FROM / output rows),
/// column name, and type.
#[derive(Clone, Debug)]
pub struct QCol {
    pub qual: String,
    pub name: String,
    pub ty: ColType,
    /// v0.23: hidden from `*` and unqualified name resolution, but still
    /// reachable by qualified reference and `qual.*`. Used for the
    /// preserved originals of merged `JOIN ... USING` / `NATURAL` key
    /// columns and for `USING (...) AS alias` exposure copies.
    pub hidden: bool,
    /// v0.23: position of this column within its source relation's
    /// schema. `qual.*` expands a qualifier's columns in source order
    /// (PostgreSQL), which differs from merged-join output order because
    /// the hidden key originals sort after the pass-through columns.
    pub src_ord: u32,
}

/// v0.23: indices of `schema` whose qualifier is `qual`, in the
/// qualifier's source-column order. PostgreSQL expands `qual.*` in the
/// table's own column order; for a merged `USING`/`NATURAL` join the
/// hidden key originals carry their side's source ordinals, so this
/// sorts them back into side order instead of merged output order.
pub(crate) fn qual_star_order(schema: &[QCol], qual: &str) -> Vec<usize> {
    let mut idx: Vec<usize> = schema
        .iter()
        .enumerate()
        .filter(|(_, c)| c.qual == qual)
        .map(|(i, _)| i)
        .collect();
    // Stable: columns without a meaningful ordinal (plain tables built
    // before v0.23 call sites, virtual catalogs) keep schema order.
    idx.sort_by_key(|&i| schema[i].src_ord);
    idx
}

/// v1.43: the qualifier's column values in `qual_star_order` — the flat
/// expansion of `qual.*` used by `ROW(qual.*, ...)` (PG19 expands the
/// star into the row's field list; it is not a nested whole-row value).
/// Shares the innermost-first scope walk with `eval_wholerow`, so the
/// `JOIN ... USING ... AS alias` quirk (alias exposes only merged keys)
/// is honored identically. Unknown qualifier is PG19's 42703.
pub(crate) fn wholerow_flat_values(scopes: &[Scope], qual: &str) -> Result<Vec<Value>, ExecError> {
    for sc in scopes.iter().rev() {
        let idx = qual_star_order(sc.schema, qual);
        if idx.is_empty() {
            continue;
        }
        return Ok(idx.into_iter().map(|i| sc.row[i].clone()).collect());
    }
    Err(exec_err(
        "42703",
        format!("missing FROM-clause entry for table \"{qual}\""),
    ))
}

/// v0.73: evaluate a PG19 whole-row Var (`tbl` / `tbl.*` in expression
/// position) to a composite `Value::Record`. The field order is the
/// qualifier's source-column order — exactly matching target-list
/// `tbl.*` expansion via `qual_star_order`. Hidden join-original columns
/// are skipped the same way. An unknown qualifier is PG19's 42703.
pub(crate) fn eval_wholerow(scopes: &[Scope], qual: &str) -> Result<Value, ExecError> {
    for sc in scopes.iter().rev() {
        let idx = qual_star_order(sc.schema, qual);
        if idx.is_empty() {
            continue;
        }
        // PG19: a whole-row reference to a FUNCTION scan whose
        // result is a scalar (setof int etc.) is the scalar
        // itself, not a one-field record — e.g.
        // `FROM pg_stat_get_backend_idset() beid` with bare
        // `beid` in expressions. Composite sources keep the
        // record shape.
        if idx.len() == 1 {
            let c = &sc.schema[idx[0]];
            if matches!(
                c.name.as_str(),
                "pg_stat_get_backend_idset" | "generate_series"
            ) {
                return Ok(sc.row[idx[0]].clone());
            }
        }
        let fields: Vec<(String, Value)> = idx
            .into_iter()
            .map(|i| {
                let c = &sc.schema[i];
                (c.name.clone(), sc.row[i].clone())
            })
            .collect();
        // v2.52: a whole-row reference whose fields are all NULL is the
        // SQL NULL datum, not a record of NULLs (PG19: a whole-row Var
        // over a null-extended outer-join row yields NULL — the
        // varnullingrels rule — and this engine's aggregate path has
        // treated an all-NULL record as null since v0.73 via
        // `value_is_null`). Rendering the record instead produced
        // `(,,)` where PG prints an empty (NULL) field. The engine does
        // not track null-extension provenance, so the rule is limited
        // to multi-field records: a genuine single-field all-NULL
        // record (e.g. `SELECT foo FROM (SELECT NULL) foo`) is a real
        // record datum in PG and renders `()`, not NULL.
        if fields.len() > 1 && fields.iter().all(|(_, v)| crate::storage::value_is_null(v)) {
            return Ok(Value::Null);
        }
        return Ok(Value::Record(fields));
    }
    Err(exec_err(
        "42703",
        format!("missing FROM-clause entry for table \"{qual}\""),
    ))
}

/// v0.73: `row_to_json(record)` (json.c): one JSON object, field names as
/// keys, values per PG's `datum_to_json` — strings quoted with JSON
/// escapes, numbers/bools bare, NULL as `null`. Nested records recurse.
/// Carried as `Value::Text` typed `ColType::Json`.
pub(crate) fn row_to_json_text(fields: &[(String, Value)]) -> String {
    fn esc(s: &str, out: &mut String) {
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
    }
    fn val(v: &Value, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Record(fs) => out.push_str(&row_to_json_text(fs)),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            // v0.35: bpchar renders rtrimmed in casts, but json.c uses the
            // value's output text; keep the stored text form here.
            Value::Text(s) | Value::BpChar(s) => {
                out.push('"');
                esc(s, out);
                out.push('"');
            }
            other => match other.to_text() {
                Some(t) => {
                    // Numeric-likes render bare; anything else is quoted.
                    let bare = matches!(
                        other,
                        Value::SmallInt(_)
                            | Value::Int(_)
                            | Value::BigInt(_)
                            | Value::Float4(_)
                            | Value::Float(_)
                            | Value::Numeric(_)
                    );
                    if bare {
                        out.push_str(&t);
                    } else {
                        out.push('"');
                        esc(&t, out);
                        out.push('"');
                    }
                }
                None => out.push_str("null"),
            },
        }
    }
    let mut out = String::from("{");
    for (i, (name, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        esc(name, &mut out);
        out.push_str("\":");
        val(v, &mut out);
    }
    out.push('}');
    out
}

/// v0.76: `json_array(...)` — the SQL/JSON array constructor (PG19).
/// Elements render like json.c values (numbers bare, strings quoted,
/// NULL as `null`), joined with ", " inside brackets.
pub(crate) fn json_array_text(vals: &[Value]) -> String {
    fn esc(s: &str, out: &mut String) {
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
    }
    fn val(v: &Value, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Text(s) | Value::BpChar(s) => {
                out.push('"');
                esc(s, out);
                out.push('"');
            }
            other => match other.to_text() {
                Some(t) => {
                    let bare = matches!(
                        other,
                        Value::SmallInt(_)
                            | Value::Int(_)
                            | Value::BigInt(_)
                            | Value::Float4(_)
                            | Value::Float(_)
                            | Value::Numeric(_)
                    );
                    if bare {
                        out.push_str(&t);
                    } else {
                        out.push('"');
                        esc(&t, out);
                        out.push('"');
                    }
                }
                None => out.push_str("null"),
            },
        }
    }
    let mut out = String::from("[");
    for (i, v) in vals.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        val(v, &mut out);
    }
    out.push(']');
    out
}

/// v1.17: one base-table row's provenance: the range qualifier (alias) at
/// scan time, the table (or partition leaf / inheritance child) holding
/// the row, and the row-version id. The qualifier lets `a.xmin` pick the
/// right row when the same table appears twice in the FROM list; the
/// table name keeps `tableoid`, `FOR UPDATE`, and `pg_column_compression`
/// working as before.
#[derive(Clone, Debug)]
pub struct RowProv {
    pub qual: String,
    pub table: String,
    pub row_id: u64,
}

/// One working row: cell values parallel to the schema, plus provenance —
/// one [`RowProv`] per contributing base-table row — used by
/// SELECT ... FOR UPDATE (and, since v1.17, by `tableoid`/`xmin`/`xmax`).
#[derive(Clone, Debug, Default)]
pub struct QRow {
    pub cells: Row,
    pub prov: Vec<RowProv>,
}

/// v0.37: does this statement (or anything nested inside it, including
/// subqueries and CTE bodies) call `pg_column_compression`? Used to
/// decide `need_prov` for the FROM scan. Descending into subqueries is a
/// safe over-approximation for the outer level (it only populates
/// provenance that may go unused) and it is *required* for correlated
/// subqueries, whose `pg_column_compression(t.c)` needs the outer
/// query's rows to carry provenance; each nested level also computes
/// its own `need_prov` from its own statement.
pub(crate) fn stmt_uses_pg_column_compression(stmt: &SelectStmt) -> bool {
    fn expr_uses(e: &Expr) -> bool {
        match e {
            Expr::CurrentOf(_) => false,
            Expr::Func { name, args } => {
                if name == "pg_column_compression" {
                    return true;
                }
                args.iter().any(expr_uses)
            }
            // v0.95: named args are transparent to inspection.
            Expr::NamedArg { expr, .. } => expr_uses(expr),
            // v2.21: collation wrappers are transparent to inspection.
            Expr::Collate { expr, .. } | Expr::CollationFor { expr } => expr_uses(expr),
            // v0.79: array constructors/subscripts/slices recurse into
            // their operands.
            Expr::ArrayCtor { elems, .. } => elems.iter().any(expr_uses),
            Expr::Subscript { array, indices } => expr_uses(array) || indices.iter().any(expr_uses),
            Expr::Slice { array, bounds } => {
                expr_uses(array)
                    || bounds.iter().any(|(l, u)| {
                        l.as_deref().map(expr_uses).unwrap_or(false)
                            || u.as_deref().map(expr_uses).unwrap_or(false)
                    })
            }
            Expr::Column { .. }
            | Expr::ResolvedCol { .. }
            | Expr::WholeRow { .. }
            | Expr::Literal(_)
            | Expr::Param(_) => false,
            Expr::Arith { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Cast { expr, .. } => expr_uses(expr),
            // v0.81: row constructors, named casts and field accesses
            // recurse into their operand(s).
            Expr::CastNamed { expr, .. } => expr_uses(expr),
            // v1.86: AT TIME ZONE.
            Expr::AtTimeZone { expr, zone } => {
                expr_uses(expr) || zone.as_deref().map(expr_uses).unwrap_or(false)
            }
            Expr::Row(elems) => elems.iter().any(expr_uses),
            Expr::FieldAccess { expr, .. } => expr_uses(expr),
            Expr::Concat(a, b) => expr_uses(a) || expr_uses(b),
            Expr::JsonOp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Like {
                expr,
                pattern,
                escape,
                ..
            } => expr_uses(expr) || expr_uses(pattern) || escape.as_deref().is_some_and(expr_uses),
            // v0.68: regex match visits both operands.
            Expr::Regex { expr, pattern, .. } => expr_uses(expr) || expr_uses(pattern),
            Expr::Between {
                expr, low, high, ..
            } => expr_uses(expr) || expr_uses(low) || expr_uses(high),
            Expr::IsBool { expr, .. } => expr_uses(expr),
            Expr::Extract { from, .. } => expr_uses(from),
            Expr::Cmp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::And(a, b) | Expr::Or(a, b) => expr_uses(a) || expr_uses(b),
            Expr::Not(e) | Expr::BitNot(e) | Expr::Neg(e) => expr_uses(e),
            // v0.55: CASE (any arm may reference the column).
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                operand.as_deref().is_some_and(expr_uses)
                    || whens.iter().any(|(k, r)| expr_uses(k) || expr_uses(r))
                    || else_.as_deref().is_some_and(expr_uses)
            }
            Expr::IsNull { expr, .. } => expr_uses(expr),
            Expr::IsDistinctFrom { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Agg { arg, arg2, .. } => {
                arg.as_deref().is_some_and(expr_uses) || arg2.as_deref().is_some_and(expr_uses)
            }
            // v1.30: ordered-set aggregates — scan direct args, the
            // WITHIN GROUP sort keys, and the FILTER.
            Expr::WithinGroup {
                direct_args,
                within_order_by,
                filter,
                ..
            } => {
                direct_args.iter().any(expr_uses)
                    || within_order_by.iter().any(|o| expr_uses(&o.expr))
                    || filter.as_deref().is_some_and(expr_uses)
            }
            Expr::ScalarSub(s) => stmt_uses_pg_column_compression(s),
            Expr::ArraySubquery(s) => stmt_uses_pg_column_compression(s),
            Expr::JsonArraySubq { query, .. } => stmt_uses_pg_column_compression(query),
            Expr::InSub { expr, sub, .. } => {
                expr_uses(expr) || stmt_uses_pg_column_compression(sub)
            }
            // v0.87: quantified comparison and user operator.
            Expr::Quantified { left, sub, .. } => {
                expr_uses(left) || stmt_uses_pg_column_compression(sub)
            }
            Expr::UserOp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Exists { sub, .. } => stmt_uses_pg_column_compression(sub),
            Expr::Window {
                args,
                partition_by,
                order_by,
                ..
            } => {
                args.iter().any(expr_uses)
                    || partition_by.iter().any(expr_uses)
                    || order_by.iter().any(|o| expr_uses(&o.expr))
            }
        }
    }
    stmt.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_uses(expr),
        _ => false,
    }) || stmt.where_.as_ref().is_some_and(expr_uses)
        || stmt.group_by.iter().flatten().any(expr_uses)
        || stmt.having.as_ref().is_some_and(expr_uses)
        || stmt.order_by.iter().any(|o| expr_uses(&o.expr))
        // v0.52: DISTINCT ON expressions can call it too.
        || stmt.distinct_on.iter().any(expr_uses)
        || stmt.with.iter().any(|c| match &c.body {
            CteBody::Simple(s) => stmt_uses_pg_column_compression(s),
            CteBody::Union { left, right, .. } => {
                stmt_uses_pg_column_compression(left) || stmt_uses_pg_column_compression(right)
            }
            // v1.39: a data-modifying CTE body runs through exec_insert
            // (which handles its own RETURNING provenance); it never
            // forces provenance on the outer query.
            CteBody::Dml(_) => false,
        })
}

/// v1.13: does this statement (or anything nested inside it) reference the
/// `tableoid` system column? Used to decide `need_prov` for the FROM scan,
/// following the `stmt_uses_pg_column_compression` pattern. The `tableoid`
/// value varies per row (the OID of the partition leaf holding the row),
/// so provenance must be populated when it is referenced.
pub(crate) fn stmt_uses_tableoid(stmt: &SelectStmt) -> bool {
    fn expr_uses(e: &Expr) -> bool {
        match e {
            Expr::CurrentOf(_) => false,
            Expr::Column { name, .. } => name == "tableoid",
            Expr::Func { args, .. } => args.iter().any(expr_uses),
            Expr::NamedArg { expr, .. } => expr_uses(expr),
            // v2.21: collation wrappers are transparent to inspection.
            Expr::Collate { expr, .. } | Expr::CollationFor { expr } => expr_uses(expr),
            Expr::ArrayCtor { elems, .. } => elems.iter().any(expr_uses),
            Expr::Subscript { array, indices } => expr_uses(array) || indices.iter().any(expr_uses),
            Expr::Slice { array, bounds } => {
                expr_uses(array)
                    || bounds.iter().any(|(l, u)| {
                        l.as_deref().is_some_and(expr_uses) || u.as_deref().is_some_and(expr_uses)
                    })
            }
            Expr::ResolvedCol { .. }
            | Expr::WholeRow { .. }
            | Expr::Literal(_)
            | Expr::Param(_) => false,
            Expr::Arith { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Cast { expr, .. } => expr_uses(expr),
            Expr::CastNamed { expr, .. } => expr_uses(expr),
            // v1.86: AT TIME ZONE.
            Expr::AtTimeZone { expr, zone } => {
                expr_uses(expr) || zone.as_deref().map(expr_uses).unwrap_or(false)
            }
            Expr::Row(elems) => elems.iter().any(expr_uses),
            Expr::FieldAccess { expr, .. } => expr_uses(expr),
            Expr::Concat(a, b) => expr_uses(a) || expr_uses(b),
            Expr::JsonOp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Like {
                expr,
                pattern,
                escape,
                ..
            } => expr_uses(expr) || expr_uses(pattern) || escape.as_deref().is_some_and(expr_uses),
            Expr::Regex { expr, pattern, .. } => expr_uses(expr) || expr_uses(pattern),
            Expr::Between {
                expr, low, high, ..
            } => expr_uses(expr) || expr_uses(low) || expr_uses(high),
            Expr::IsBool { expr, .. } => expr_uses(expr),
            Expr::Extract { from, .. } => expr_uses(from),
            Expr::Cmp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::And(a, b) | Expr::Or(a, b) => expr_uses(a) || expr_uses(b),
            Expr::Not(e) | Expr::BitNot(e) | Expr::Neg(e) => expr_uses(e),
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                operand.as_deref().is_some_and(expr_uses)
                    || whens.iter().any(|(k, r)| expr_uses(k) || expr_uses(r))
                    || else_.as_deref().is_some_and(expr_uses)
            }
            Expr::IsNull { expr, .. } => expr_uses(expr),
            Expr::IsDistinctFrom { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Agg { arg, arg2, .. } => {
                arg.as_deref().is_some_and(expr_uses) || arg2.as_deref().is_some_and(expr_uses)
            }
            // v1.30: ordered-set aggregates — scan direct args, the
            // WITHIN GROUP sort keys, and the FILTER.
            Expr::WithinGroup {
                direct_args,
                within_order_by,
                filter,
                ..
            } => {
                direct_args.iter().any(expr_uses)
                    || within_order_by.iter().any(|o| expr_uses(&o.expr))
                    || filter.as_deref().is_some_and(expr_uses)
            }
            Expr::ScalarSub(s) => stmt_uses_tableoid(s),
            Expr::ArraySubquery(s) => stmt_uses_tableoid(s),
            Expr::JsonArraySubq { query, .. } => stmt_uses_tableoid(query),
            Expr::InSub { expr, sub, .. } => expr_uses(expr) || stmt_uses_tableoid(sub),
            Expr::Quantified { left, sub, .. } => expr_uses(left) || stmt_uses_tableoid(sub),
            Expr::UserOp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Exists { sub, .. } => stmt_uses_tableoid(sub),
            Expr::Window {
                args,
                partition_by,
                order_by,
                ..
            } => {
                args.iter().any(expr_uses)
                    || partition_by.iter().any(expr_uses)
                    || order_by.iter().any(|o| expr_uses(&o.expr))
            }
        }
    }
    stmt.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_uses(expr),
        _ => false,
    }) || stmt.where_.as_ref().is_some_and(expr_uses)
        || stmt.group_by.iter().flatten().any(expr_uses)
        || stmt.having.as_ref().is_some_and(expr_uses)
        || stmt.order_by.iter().any(|o| expr_uses(&o.expr))
        || stmt.distinct_on.iter().any(expr_uses)
        || stmt.with.iter().any(|c| match &c.body {
            CteBody::Simple(s) => stmt_uses_tableoid(s),
            CteBody::Union { left, right, .. } => {
                stmt_uses_tableoid(left) || stmt_uses_tableoid(right)
            }
            // v1.39: see above — a DML CTE body never forces outer provenance.
            CteBody::Dml(_) => false,
        })
}

/// v1.17: does this statement (or anything nested inside it) reference
/// the `xmin`/`xmax` system columns? Used to decide `need_prov` for the
/// FROM scan, following the `stmt_uses_tableoid` pattern — the values
/// vary per row (the row's MVCC version header), so provenance must be
/// populated when they are referenced.
/// v1.40: also covers `ctid`/`cmin`/`cmax`, which read the same
/// per-row provenance.
pub(crate) fn stmt_uses_xmin_xmax(stmt: &SelectStmt) -> bool {
    fn expr_uses(e: &Expr) -> bool {
        match e {
            Expr::CurrentOf(_) => false,
            Expr::Column { name, .. } => {
                name == "xmin"
                    || name == "xmax"
                    || name == "ctid"
                    || name == "cmin"
                    || name == "cmax"
            }
            Expr::Func { args, .. } => args.iter().any(expr_uses),
            Expr::NamedArg { expr, .. } => expr_uses(expr),
            // v2.21: collation wrappers are transparent to inspection.
            Expr::Collate { expr, .. } | Expr::CollationFor { expr } => expr_uses(expr),
            Expr::ArrayCtor { elems, .. } => elems.iter().any(expr_uses),
            Expr::Subscript { array, indices } => expr_uses(array) || indices.iter().any(expr_uses),
            Expr::Slice { array, bounds } => {
                expr_uses(array)
                    || bounds.iter().any(|(l, u)| {
                        l.as_deref().is_some_and(expr_uses) || u.as_deref().is_some_and(expr_uses)
                    })
            }
            Expr::ResolvedCol { .. }
            | Expr::WholeRow { .. }
            | Expr::Literal(_)
            | Expr::Param(_) => false,
            Expr::Arith { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Cast { expr, .. } => expr_uses(expr),
            Expr::CastNamed { expr, .. } => expr_uses(expr),
            // v1.86: AT TIME ZONE.
            Expr::AtTimeZone { expr, zone } => {
                expr_uses(expr) || zone.as_deref().map(expr_uses).unwrap_or(false)
            }
            Expr::Row(elems) => elems.iter().any(expr_uses),
            Expr::FieldAccess { expr, .. } => expr_uses(expr),
            Expr::Concat(a, b) => expr_uses(a) || expr_uses(b),
            Expr::JsonOp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Like {
                expr,
                pattern,
                escape,
                ..
            } => expr_uses(expr) || expr_uses(pattern) || escape.as_deref().is_some_and(expr_uses),
            Expr::Regex { expr, pattern, .. } => expr_uses(expr) || expr_uses(pattern),
            Expr::Between {
                expr, low, high, ..
            } => expr_uses(expr) || expr_uses(low) || expr_uses(high),
            Expr::IsBool { expr, .. } => expr_uses(expr),
            Expr::Extract { from, .. } => expr_uses(from),
            Expr::Cmp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::And(a, b) | Expr::Or(a, b) => expr_uses(a) || expr_uses(b),
            Expr::Not(e) | Expr::BitNot(e) | Expr::Neg(e) => expr_uses(e),
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                operand.as_deref().is_some_and(expr_uses)
                    || whens.iter().any(|(k, r)| expr_uses(k) || expr_uses(r))
                    || else_.as_deref().is_some_and(expr_uses)
            }
            Expr::IsNull { expr, .. } => expr_uses(expr),
            Expr::IsDistinctFrom { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Agg { arg, arg2, .. } => {
                arg.as_deref().is_some_and(expr_uses) || arg2.as_deref().is_some_and(expr_uses)
            }
            // v1.30: ordered-set aggregates — scan direct args, the
            // WITHIN GROUP sort keys, and the FILTER.
            Expr::WithinGroup {
                direct_args,
                within_order_by,
                filter,
                ..
            } => {
                direct_args.iter().any(expr_uses)
                    || within_order_by.iter().any(|o| expr_uses(&o.expr))
                    || filter.as_deref().is_some_and(expr_uses)
            }
            Expr::ScalarSub(s) => stmt_uses_xmin_xmax(s),
            Expr::ArraySubquery(s) => stmt_uses_xmin_xmax(s),
            Expr::JsonArraySubq { query, .. } => stmt_uses_xmin_xmax(query),
            Expr::InSub { expr, sub, .. } => expr_uses(expr) || stmt_uses_xmin_xmax(sub),
            Expr::Quantified { left, sub, .. } => expr_uses(left) || stmt_uses_xmin_xmax(sub),
            Expr::UserOp { left, right, .. } => expr_uses(left) || expr_uses(right),
            Expr::Exists { sub, .. } => stmt_uses_xmin_xmax(sub),
            Expr::Window {
                args,
                partition_by,
                order_by,
                ..
            } => {
                args.iter().any(expr_uses)
                    || partition_by.iter().any(expr_uses)
                    || order_by.iter().any(|o| expr_uses(&o.expr))
            }
        }
    }
    stmt.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_uses(expr),
        _ => false,
    }) || stmt.where_.as_ref().is_some_and(expr_uses)
        || stmt.group_by.iter().flatten().any(expr_uses)
        || stmt.having.as_ref().is_some_and(expr_uses)
        || stmt.order_by.iter().any(|o| expr_uses(&o.expr))
        || stmt.distinct_on.iter().any(expr_uses)
        || stmt.with.iter().any(|c| match &c.body {
            CteBody::Simple(s) => stmt_uses_xmin_xmax(s),
            CteBody::Union { left, right, .. } => {
                stmt_uses_xmin_xmax(left) || stmt_uses_xmin_xmax(right)
            }
            // v1.39: see above — a DML CTE body never forces outer provenance.
            CteBody::Dml(_) => false,
        })
}

/// One scope in the column-resolution chain: a FROM source's schema+row,
/// or an outer query's row for correlated subqueries. Scopes are searched
/// innermost-first, like Postgres.
#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) schema: &'a [QCol],
    pub(crate) row: &'a [Value],
    /// v0.37: row provenance, from QRow.prov. Used by
    /// `pg_column_compression` to find the row's toast flags, and since
    /// v1.17 by `tableoid`/`xmin`/`xmax`. None for derived/computed scopes.
    pub(crate) prov: Option<&'a [RowProv]>,
}

/// Resolve `qual.name` / `name` across the scope chain (innermost first).
/// Unqualified names fall through to outer scopes (correlation); qualified
/// names must resolve in the innermost scope that contains the qualifier.
pub(crate) fn resolve_col(
    scopes: &[Scope],
    qual: Option<&str>,
    name: &str,
) -> Result<(usize, usize), ExecError> {
    // v1.26: PG19 `scanNameSpaceForRefname` checks the range name before
    // the column: inside a LATERAL namespace, a qualifier naming two
    // visible items is 42P09 `table reference "x" is ambiguous` — even
    // when the column itself would resolve cleanly, or exists in
    // neither. References resolving strictly outside the namespace (an
    // outer query level) keep PG's shadowing rule.
    if let Some(q) = qual {
        check_lateral_table_ambiguous(scopes, q)?;
    }
    for (si, sc) in scopes.iter().enumerate().rev() {
        match qual {
            Some(q) => {
                if !sc.schema.iter().any(|c| c.qual == q) {
                    continue; // qualifier not in this scope: try outward
                }
                // v2.52: a visible column wins over hidden duplicates
                // with the same (qual, name). The one real source of
                // such duplicates is a nested USING/NATURAL join: the
                // preserved hidden original of a merged key whose side
                // column is itself a merged column carries the merged
                // column's empty qualifier, so the schema holds both
                // the visible merged column and a hidden copy as
                // `("", name)`. PostgreSQL has a single namespace
                // entry there (the merged column), so a qualified
                // reference (e.g. the next USING level's generated
                // equality, whose left column has an empty qualifier)
                // resolves to it instead of raising 42702. Hidden-only
                // matches keep the old first-match/ambiguity behavior.
                let mut vis: Vec<usize> = Vec::new();
                let mut hid: Vec<usize> = Vec::new();
                for (ci, c) in sc.schema.iter().enumerate() {
                    if c.qual == q && c.name == name {
                        if c.hidden {
                            hid.push(ci);
                        } else {
                            vis.push(ci);
                        }
                    }
                }
                let found = match (vis.len(), hid.len()) {
                    (1, _) => Some(vis[0]),
                    (0, 1) => Some(hid[0]),
                    (0, 0) => None,
                    _ => {
                        return Err(exec_err(
                            "42702",
                            format!("column reference \"{}.{}\" is ambiguous", q, name),
                        ));
                    }
                };
                return found
                    .map(|ci| (si, ci))
                    .ok_or_else(|| exec_err("42703", format!("column {q}.{name} does not exist")));
            }
            None => {
                let mut found = None;
                for (ci, c) in sc.schema.iter().enumerate() {
                    // v0.23: hidden columns (preserved USING/NATURAL key
                    // originals, USING-alias copies) are invisible to
                    // unqualified references and `*`; they resolve only
                    // through a qualified reference or `qual.*`.
                    if c.hidden {
                        continue;
                    }
                    if c.name == name {
                        if found.is_some() {
                            return Err(exec_err(
                                "42702",
                                format!("column reference \"{}\" is ambiguous", name),
                            ));
                        }
                        found = Some(ci);
                    }
                }
                if let Some(ci) = found {
                    return Ok((si, ci));
                }
                // No match here: an outer scope may provide it (correlation).
            }
        }
    }
    Err(exec_err(
        "42703",
        format!("column \"{}\" does not exist", name),
    ))
}

/// v1.26: PG19 `scanNameSpaceForRefname` — inside a LATERAL namespace, a
/// qualified reference must resolve to exactly one namespace item; two
/// items sharing the qualifier is 42P09 `table reference "x" is
/// ambiguous`. Only the innermost live marker applies (PG resolves at
/// the nearest query level holding a match). PG checks the range name
/// before the column, so the qualifier need not resolve to any column.
/// A qualifier resolving strictly before the marker's base belongs to an
/// outer query level and keeps PG's shadowing rule. A marker whose base
/// lies past the end of a rebuilt shorter scope chain is stale and
/// ignored.
pub(crate) fn check_lateral_table_ambiguous(scopes: &[Scope], qual: &str) -> Result<(), ExecError> {
    let marker = LATERAL_NS.with(|s| s.borrow().last().copied());
    let Some((ns_base, _)) = marker else {
        return Ok(());
    };
    if ns_base > scopes.len() {
        return Ok(());
    }
    // Innermost scope carrying the qualifier; none means the 42703 path
    // below handles it (PG: missing FROM-clause entry — a pre-existing
    // separate divergence, not this check's business).
    let Some(si) = scopes
        .iter()
        .rposition(|sc| sc.schema.iter().any(|c| c.qual == qual))
    else {
        return Ok(());
    };
    if si < ns_base {
        return Ok(());
    }
    // PG checks the range (table) name, not the column: two namespace
    // items sharing the qualifier are ambiguous even when only one of
    // them carries the referenced column.
    let mut hits = 0;
    for sc in &scopes[ns_base..] {
        if sc.schema.iter().any(|c| c.qual == qual) {
            hits += 1;
            if hits >= 2 {
                return Err(exec_err(
                    "42P09",
                    format!("table reference \"{qual}\" is ambiguous"),
                ));
            }
        }
    }
    Ok(())
}

/// Pre-resolve every column reference at this query level of `pred` into a
/// positional `ResolvedCol`, for one fixed scope shape (`schemas`,
/// outermost first). Callgrind showed per-pair name resolution
/// (`resolve_col` + string compares) costing ~20% of all instructions in a
/// join workload — the schemas don't change across the loop, so resolving
/// once up front removes it from the hot path.
///
/// Subqueries are their own query level and are left untouched: their inner
/// references resolve at runtime, still able to correlate against the live
/// outer frames. Errors are identical to per-row evaluation because the
/// same `resolve_col` does the work — against prototype scopes with empty
/// rows, since resolution only inspects schemas. Like per-row evaluation,
/// callers must only resolve when the loop would actually evaluate the
/// predicate (non-empty inputs), so error timing is unchanged.
pub(crate) fn resolve_predicate_columns(
    pred: &Expr,
    schemas: &[&[QCol]],
) -> Result<Expr, ExecError> {
    // Prototype scopes: resolve_col never touches `row`, only `schema`
    // (expr_type already uses this trick).
    let scopes: Vec<Scope> = schemas
        .iter()
        .map(|s| Scope {
            schema: s,
            row: &[],
            prov: None,
        })
        .collect();
    resolve_predicate_columns_in(pred, &scopes)
}

/// v2.39: resolve columns inside a window frame's offset expressions
/// with the same resolver as the window's other inputs.
pub(crate) fn resolve_frame_cols(
    frame: &WindowFrame,
    r: &impl Fn(&Expr) -> Result<Expr, ExecError>,
) -> Result<WindowFrame, ExecError> {
    fn bound(
        b: &FrameBound,
        r: &impl Fn(&Expr) -> Result<Expr, ExecError>,
    ) -> Result<FrameBound, ExecError> {
        Ok(match b {
            FrameBound::Preceding(e) => FrameBound::Preceding(Box::new(r(e)?)),
            FrameBound::Following(e) => FrameBound::Following(Box::new(r(e)?)),
            other => other.clone(),
        })
    }
    Ok(match frame {
        WindowFrame::Default => WindowFrame::Default,
        WindowFrame::Rows { start, end } => WindowFrame::Rows {
            start: bound(start, r)?,
            end: bound(end, r)?,
        },
        WindowFrame::Range { start, end } => WindowFrame::Range {
            start: bound(start, r)?,
            end: bound(end, r)?,
        },
        WindowFrame::Groups { start, end } => WindowFrame::Groups {
            start: bound(start, r)?,
            end: bound(end, r)?,
        },
    })
}

pub(crate) fn resolve_predicate_columns_in(
    pred: &Expr,
    scopes: &[Scope],
) -> Result<Expr, ExecError> {
    let r = |e: &Expr| resolve_predicate_columns_in(e, scopes);
    match pred {
        // v2.47: WHERE CURRENT OF has no columns to resolve.
        Expr::CurrentOf(_) => Ok(pred.clone()),
        Expr::Column { table, name } => {
            match resolve_col(scopes, table.as_deref(), name) {
                Ok((frame, idx)) => Ok(Expr::ResolvedCol { frame, idx }),
                Err(e) => {
                    // v0.73: PG19 whole-row fallback at plan time (see
                    // eval_expr): a bare range name becomes a whole-row Var.
                    if table.is_none()
                        && e.code == "42703"
                        && scopes
                            .iter()
                            .any(|sc| sc.schema.iter().any(|c| c.qual == *name))
                    {
                        return Ok(Expr::WholeRow { qual: name.clone() });
                    }
                    Err(e)
                }
            }
        }
        // v0.73: whole-row refs validate the qualifier at plan time
        // (PG19 42703), then resolve per row at runtime.
        Expr::WholeRow { qual } => {
            if !scopes
                .iter()
                .any(|sc| sc.schema.iter().any(|c| c.qual == *qual))
            {
                return Err(exec_err(
                    "42703",
                    format!("missing FROM-clause entry for table \"{qual}\""),
                ));
            }
            Ok(pred.clone())
        }
        // Leaves and already-resolved nodes pass through (idempotent).
        Expr::ResolvedCol { .. } | Expr::Literal(_) | Expr::Param(_) => Ok(pred.clone()),
        // Separate query levels: runtime resolution (correlation intact).
        Expr::ScalarSub(_)
        | Expr::JsonArraySubq { .. }
        | Expr::ArraySubquery(_)
        | Expr::InSub { .. }
        | Expr::Exists { .. } => Ok(pred.clone()),
        // v0.87: quantified comparison — resolve the outer `left`, leave
        // the subquery for runtime resolution (like InSub).
        Expr::Quantified {
            left,
            op,
            quant,
            sub,
        } => Ok(Expr::Quantified {
            left: Box::new(r(left)?),
            op: op.clone(),
            quant: *quant,
            sub: sub.clone(),
        }),
        Expr::UserOp { op, left, right } => Ok(Expr::UserOp {
            op: op.clone(),
            left: Box::new(r(left)?),
            right: Box::new(r(right)?),
        }),
        Expr::Arith { op, left, right } => Ok(Expr::Arith {
            op: *op,
            left: Box::new(r(left)?),
            right: Box::new(r(right)?),
        }),
        Expr::Concat(a, b) => Ok(Expr::Concat(Box::new(r(a)?), Box::new(r(b)?))),
        // v1.82: JSON operators — resolve columns in both operands.
        Expr::JsonOp { op, left, right } => Ok(Expr::JsonOp {
            op: *op,
            left: Box::new(r(left)?),
            right: Box::new(r(right)?),
        }),
        // v0.79: array expressions rebuild with resolved operands.
        Expr::ArrayCtor { elems, nested } => Ok(Expr::ArrayCtor {
            elems: elems.iter().map(r).collect::<Result<Vec<_>, _>>()?,
            nested: *nested,
        }),
        Expr::Subscript { array, indices } => Ok(Expr::Subscript {
            array: Box::new(r(array)?),
            indices: indices.iter().map(r).collect::<Result<Vec<_>, _>>()?,
        }),
        Expr::Slice { array, bounds } => Ok(Expr::Slice {
            array: Box::new(r(array)?),
            bounds: bounds
                .iter()
                .map(|(l, u)| {
                    Ok((
                        l.as_deref().map(r).transpose()?.map(Box::new),
                        u.as_deref().map(r).transpose()?.map(Box::new),
                    ))
                })
                .collect::<Result<Vec<_>, _>>()?,
        }),
        // v1.86: AT TIME ZONE rebuilds with resolved operands.
        Expr::AtTimeZone { expr, zone } => Ok(Expr::AtTimeZone {
            expr: Box::new(r(expr)?),
            zone: zone.as_deref().map(r).transpose()?.map(Box::new),
        }),
        Expr::Cast {
            expr,
            to,
            written,
            ts_typmod,
        } => Ok(Expr::Cast {
            expr: Box::new(r(expr)?),
            to: *to,
            written: written.clone(),
            ts_typmod: *ts_typmod,
        }),
        // v0.81: named casts, row constructors and field accesses
        // rebuild with resolved operands.
        Expr::CastNamed { expr, name } => Ok(Expr::CastNamed {
            expr: Box::new(r(expr)?),
            name: name.clone(),
        }),
        Expr::Row(elems) => Ok(Expr::Row(
            elems.iter().map(r).collect::<Result<Vec<_>, _>>()?,
        )),
        Expr::FieldAccess { expr, field } => Ok(Expr::FieldAccess {
            expr: Box::new(r(expr)?),
            field: field.clone(),
        }),
        Expr::Like {
            expr,
            pattern,
            not,
            ilike,
            escape,
        } => Ok(Expr::Like {
            expr: Box::new(r(expr)?),
            pattern: Box::new(r(pattern)?),
            not: *not,
            ilike: *ilike,
            escape: escape.as_ref().map(|e| r(e)).transpose()?.map(Box::new),
        }),
        // v0.68: regex match rewrite.
        Expr::Regex {
            expr,
            pattern,
            not,
            case_insensitive,
        } => Ok(Expr::Regex {
            expr: Box::new(r(expr)?),
            pattern: Box::new(r(pattern)?),
            not: *not,
            case_insensitive: *case_insensitive,
        }),
        Expr::Between {
            expr,
            low,
            high,
            neg,
        } => Ok(Expr::Between {
            expr: Box::new(r(expr)?),
            low: Box::new(r(low)?),
            high: Box::new(r(high)?),
            neg: *neg,
        }),
        Expr::IsBool { expr, neg, val } => Ok(Expr::IsBool {
            expr: Box::new(r(expr)?),
            neg: *neg,
            val: *val,
        }),
        Expr::Func { name, args } => Ok(Expr::Func {
            name: name.clone(),
            args: args.iter().map(r).collect::<Result<Vec<_>, _>>()?,
        }),
        // v0.95: named args are transparent to column resolution.
        Expr::NamedArg { name, expr } => Ok(Expr::NamedArg {
            name: name.clone(),
            expr: Box::new(r(expr)?),
        }),
        // v2.21: collation wrappers resolve through to their operand.
        Expr::Collate { name, expr } => Ok(Expr::Collate {
            name: name.clone(),
            expr: Box::new(r(expr)?),
        }),
        Expr::CollationFor { expr } => Ok(Expr::CollationFor {
            expr: Box::new(r(expr)?),
        }),
        Expr::Extract { field, from } => Ok(Expr::Extract {
            field: field.clone(),
            from: Box::new(r(from)?),
        }),
        Expr::Cmp { op, left, right } => Ok(Expr::Cmp {
            op: *op,
            left: Box::new(r(left)?),
            right: Box::new(r(right)?),
        }),
        Expr::And(a, b) => Ok(Expr::And(Box::new(r(a)?), Box::new(r(b)?))),
        Expr::Or(a, b) => Ok(Expr::Or(Box::new(r(a)?), Box::new(r(b)?))),
        Expr::Not(x) => Ok(Expr::Not(Box::new(r(x)?))),
        Expr::BitNot(x) => Ok(Expr::BitNot(Box::new(r(x)?))),
        Expr::Neg(x) => Ok(Expr::Neg(Box::new(r(x)?))),
        // v0.55: resolve columns inside every CASE arm.
        Expr::Case {
            operand,
            whens,
            else_,
        } => Ok(Expr::Case {
            operand: operand.as_deref().map(r).transpose()?.map(Box::new),
            whens: whens
                .iter()
                .map(|(k, v)| Ok((Box::new(r(k)?), Box::new(r(v)?))))
                .collect::<Result<Vec<_>, _>>()?,
            else_: else_.as_deref().map(r).transpose()?.map(Box::new),
        }),
        Expr::IsNull { expr, neg } => Ok(Expr::IsNull {
            expr: Box::new(r(expr)?),
            neg: *neg,
        }),
        Expr::IsDistinctFrom { left, right, neg } => Ok(Expr::IsDistinctFrom {
            left: Box::new(r(left)?),
            right: Box::new(r(right)?),
            neg: *neg,
        }),
        // Can't occur in a JOIN ON (rejected by validation), but resolve
        // the argument rather than choke if one ever arrives.
        Expr::Agg {
            func,
            arg,
            distinct,
            arg2,
            agg_order_by,
            filter,
            written,
        } => Ok(Expr::Agg {
            func: *func,
            arg: arg.as_ref().map(|a| r(a).map(Box::new)).transpose()?,
            distinct: *distinct,
            arg2: arg2.as_ref().map(|a| r(a).map(Box::new)).transpose()?,
            // v0.92: resolve columns in the in-aggregate ORDER BY.
            agg_order_by: agg_order_by
                .iter()
                .map(|o| {
                    Ok(OrderTerm {
                        expr: r(&o.expr)?,
                        desc: o.desc,
                        nulls_first: o.nulls_first,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            // v1.29: resolve columns in FILTER (same row scope as the
            // aggregate arguments).
            filter: filter.as_ref().map(|f| r(f).map(Box::new)).transpose()?,
            written: written.clone(),
        }),
        // v1.30: resolve columns in an ordered-set aggregate — the
        // direct args, the WITHIN GROUP sort keys, and the FILTER
        // (all in the same row scope as ordinary aggregate args).
        Expr::WithinGroup {
            func,
            direct_args,
            within_order_by,
            filter,
        } => Ok(Expr::WithinGroup {
            func: *func,
            direct_args: direct_args
                .iter()
                .map(|a| r(a))
                .collect::<Result<Vec<_>, _>>()?,
            within_order_by: within_order_by
                .iter()
                .map(|o| {
                    Ok(OrderTerm {
                        expr: r(&o.expr)?,
                        desc: o.desc,
                        nulls_first: o.nulls_first,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            filter: filter.as_ref().map(|f| r(f).map(Box::new)).transpose()?,
        }),
        // v0.10: resolve columns inside window inputs.
        Expr::Window {
            func,
            args,
            distinct,
            partition_by,
            order_by,
            frame,
            wid,
            filter,
            exclusion,
            null_treatment,
            win_ref,
            written,
        } => Ok(Expr::Window {
            func: func.clone(),
            args: args.iter().map(|a| r(a)).collect::<Result<Vec<_>, _>>()?,
            distinct: *distinct,
            partition_by: partition_by
                .iter()
                .map(|p| r(p))
                .collect::<Result<Vec<_>, _>>()?,
            order_by: order_by
                .iter()
                .map(|o| {
                    Ok(OrderTerm {
                        expr: r(&o.expr)?,
                        desc: o.desc,
                        nulls_first: o.nulls_first,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            // v2.39: resolve columns inside frame offset expressions
            // (their scalar subqueries carry their own scope, like
            // argument subqueries).
            frame: resolve_frame_cols(frame, &r)?,
            wid: *wid,
            // v1.29: resolve columns in FILTER (windowed aggregates only).
            filter: filter.as_ref().map(|f| r(f).map(Box::new)).transpose()?,
            // v1.31: exclusion is a plain enum — nothing to resolve.
            exclusion: exclusion.clone(),
            null_treatment: *null_treatment,
            win_ref: win_ref.clone(),
            written: written.clone(),
        }),
    }
}

/// Per-query evaluation state threaded through the v0.6 engine.
pub(crate) struct Q<'a, 'b> {
    pub(crate) eng: &'a mut Engine,
    pub(crate) snap: &'b Snapshot,
    pub(crate) own: u64,
    /// v1.21: every xid owned by the transaction (top + sub-xids), for
    /// visibility. Cloned from the StmtCtx (tiny vec).
    pub(crate) all_xids: Vec<u64>,
    /// v0.9: server-assigned session id, for session-local `currval`.
    pub(crate) session: u64,
    /// Subquery nesting depth (0 = top level).
    pub(crate) depth: usize,
    /// Sink for (table, row-version id) pairs named by FOR UPDATE, at any
    /// query level. The top-level `execute` acquires them all at once.
    pub(crate) lock_ids: &'a mut Vec<(String, u64)>,
    /// v0.10: materialized CTE bindings visible at this query level
    /// (innermost last). Shared by reference-counting so subqueries
    /// inherit them cheaply.
    pub(crate) ctes: Vec<Rc<CteBinding>>,
    /// v0.10: active window-function evaluation context. Set by the
    /// window pre-pass before projection; `Expr::Window` evaluates by
    /// looking up `values[wid][row]`.
    pub(crate) wctx: Option<WindowCtx>,
    /// v1.27: active SRF fan-out values for PG19 ProjectSet-over-Agg.
    /// `project_group_expanded` sets this per fanned row to the
    /// (SRF call, current value) pairs; `eval_grouped`'s `Expr::Func`
    /// arm returns the bound value instead of raising 42883. Empty
    /// outside the fan-out. Saved/restored across subquery boundaries
    /// (a subquery is its own query level).
    pub(crate) srf_vals: Vec<(Expr, Value)>,
    /// v2.66: grouping-set evaluation context — while `exec_agg` runs
    /// one grouping set of a grouping-sets query, this holds the
    /// union of ALL resolved sets of the level. `eval_grouped` uses
    /// it for PG19's per-set NULL semantics: an expression (or bare
    /// column) that is a grouping expression of the level but not of
    /// the current set evaluates to NULL instead of raising 42803.
    /// Saved/restored around each set and cleared at subquery levels.
    pub(crate) grouping_union: Option<Vec<Expr>>,
    /// v2.66: the enclosing grouped level's frame for GROUPING()
    /// calls inside scalar subqueries: (current set keys, current
    /// key values, union of the level's sets, level schema). PG19
    /// resolves such calls against the associated (outer) query
    /// level's grouping sets. Installed by `eval_grouped` around
    /// subquery evaluation; read by the scalar `grouping` arm.
    pub(crate) grouping_frame: Vec<(Vec<Expr>, Vec<Value>, Vec<Expr>, Vec<QCol>)>,
    /// v0.11: acting role, for privilege checks during scans and
    /// sequence-function evaluation.
    pub(crate) role: &'a str,
    /// v0.17: session is read-only — nextval/setval fail with 25006.
    pub(crate) read_only: bool,
    /// v0.11: qualifier -> real table name per query level (innermost
    /// last), for the column-privilege pre-pass. `None` = not a base
    /// table (view/CTE/derived); those are checked at their own level.
    pub(crate) priv_scopes: Vec<Vec<(String, Option<String>)>>,
    /// v1.96: privilege-check role override while expanding a view
    /// (PG checks a view's internal relations as the view owner —
    /// definer rights — unless security_invoker).
    pub(crate) priv_role_override: Option<String>,
    /// v0.80: hashed EXISTS subplan cache, shared across nested query
    /// levels by Rc (like CTE bindings): (table, column) -> materialized
    /// inner key set. Built lazily on first probe; the statement
    /// snapshot is fixed so one build serves every row.
    pub(crate) hashed_exists: Rc<RefCell<HashMap<(String, String), Rc<HashedExists>>>>,
    /// v0.80: uncorrelated IN-subquery result cache, shared the same
    /// way: previously seen subqueries and their materialized outputs.
    /// Keyed by the `SelectStmt`'s address rather than AST equality
    /// (Bolt, 2026-09-29): `sub: &SelectStmt` is always the same borrowed
    /// AST node — part of the statement's own WHERE-clause tree, walked
    /// by reference on every row, never cloned per row — for the entire
    /// lifetime of one statement's execution (the only scope this cache
    /// is ever shared across, via `Rc::clone`, never persisted past it).
    /// A pointer compare is equivalent to the AST-equality compare it
    /// replaces for that lookup and avoids re-walking the whole subquery
    /// tree on every probed row.
    pub(crate) hashed_in: Rc<RefCell<Vec<(*const SelectStmt, Rc<HashedIn>)>>>,
    /// v1.36: IMMUTABLE SQL-function result cache (PG19
    /// `evaluate_function`, optimizer/util/clauses.c: constant-folding
    /// calls whose arguments are all row-constant and whose body is
    /// provably row-independent and side-effect-free). Keyed by
    /// (function name, canonical argument values); shared across nested
    /// query levels by Rc exactly like `hashed_exists`. The statement
    /// snapshot is fixed, so one body execution serves every identical
    /// call in the statement. Nothing is cached on error; anything not
    /// provably fold-safe fails open to the per-row path.
    pub(crate) immutable_fn_cache: Rc<RefCell<HashMap<ImmutableFnKey, Value>>>,
    /// v1.37: planner-time Const substitution for IMMUTABLE SQL-function
    /// calls (PG19 `eval_const_expressions`/`evaluate_function`): a
    /// per-statement call-site memo keyed by the `Expr::Func` node's
    /// address. Once a fold-eligible node evaluates, it behaves as a
    /// Const for the rest of the statement — later evaluations skip
    /// argument evaluation, the eligibility walk, and the value-keyed
    /// cache entirely. Sound because a statement-AST node's scope
    /// chain, visible CTE set, and statement snapshot are fixed for the
    /// whole execution, so the first evaluation's eligibility verdict
    /// holds for every later one. Pointer keys are never dereferenced,
    /// only compared/hashed (the v1.29 `hashed_in` precedent). Fresh
    /// per statement entry, cloned across nested query levels;
    /// `run_func_body` installs a FRESH map (never the shared one) —
    /// body ASTs are cloned per body execution, so a shared map could
    /// see a dangling pointer from a dropped clone alias a later
    /// clone's node.
    pub(crate) plan_fold_memo: Rc<RefCell<HashMap<*const Expr, Value>>>,
    /// v0.89: statement-local UPDATE overlay — (destination table,
    /// row-version id, new cell values) for rows already processed by
    /// the in-flight UPDATE. Only *volatile* SQL function bodies see
    /// it (PG19: a volatile function observes the statement's own
    /// earlier row updates, while stable/immutable ones see the
    /// statement snapshot). Plain subqueries and stable/immutable
    /// function bodies always get `None`. The overlay is a plan, not
    /// a mutation: nothing is written to storage until the whole
    /// UPDATE succeeds, so statement atomicity is preserved.
    pub(crate) pending_updates: Option<Rc<RefCell<Vec<(String, u64, Row)>>>>,
    /// v1.33: statement write context for DML inside SQL function
    /// bodies (see `QWrite`). Forwarded through every nested query
    /// level of the same statement; `None` only for
    /// statement-detached evaluations (partition-key probes, column
    /// defaults, constraint checks). A SQL function with a DML body
    /// called from such a level fails with an honest 0A000.
    pub(crate) write: Option<QWrite<'a>>,
}

/// v1.36: cache key for the IMMUTABLE SQL-function result cache:
/// (function name, canonical argument values). The raw `Value` has no
/// `Eq + Hash`, so arguments are encoded canonically: floats by bit
/// pattern (`-0.0` vs `0.0` and NaN payloads, which `PartialEq` and
/// text rendering conflate, hash distinctly).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ImmutableFnKey {
    pub(crate) name: String,
    pub(crate) args: Vec<FnKeyVal>,
}

/// v1.36: canonical, hashable encoding of one argument `Value`.
/// The `match` in `fn_key_val` is exhaustive, so adding a variant to
/// `Value` without extending this enum is a compile error — a new
/// variant can never silently alias an old one's key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FnKeyVal {
    SmallInt(i16),
    Int(i64),
    BigInt(i64),
    Float4(u32),
    Float(u64),
    Numeric {
        unscaled: i128,
        scale: i32,
        dscale: i32,
        special: u8,
        big: Option<Box<crate::storage::BigUint>>,
    },
    Text(String),
    // v1.83: jsonb keys distinctly from text (a jsonb argument must
    // not alias a text argument's cache key).
    Jsonb(String),
    // v2.42: xml cache keys (stored text).
    Xml(String),
    // v1.85: jsonpath cache keys (rendered text).
    Jsonpath(String),
    // v1.88: range / multirange cache keys (canonical text; distinct
    // variants so a range never aliases a multirange or text key).
    Range(String),
    Multirange(String),
    // v1.94: tsvector / tsquery cache keys (canonical text).
    TsVector(String),
    TsQuery(String),
    BpChar(String),
    SingleChar(u8),
    Bool(bool),
    Date(i32),
    Timestamp(i64),
    Timestamptz(i64),
    // v1.86: datetime family cache keys.
    Time(i64),
    TimeTz(i64, i32),
    Interval {
        months: i32,
        days: i32,
        micros: i64,
    },
    Bytea(Vec<u8>),
    // v1.39: bit length matters (trailing bits are padding).
    BitString {
        bitlen: u32,
        bytes: Vec<u8>,
    },
    Uuid([u8; 16]),
    PgLsn(u64),
    Tid(u32, u32), // v1.40
    Record(Vec<(String, FnKeyVal)>),
    Array {
        elem: u8,
        dims: Vec<i32>,
        lower: Vec<i32>,
        elems: Vec<FnKeyVal>,
    },
    Null,
}

/// v1.36: encode one argument value into its canonical cache-key form.
pub(crate) fn fn_key_val(v: &Value) -> FnKeyVal {
    match v {
        Value::SmallInt(x) => FnKeyVal::SmallInt(*x),
        Value::Int(x) => FnKeyVal::Int(*x),
        Value::BigInt(x) => FnKeyVal::BigInt(*x),
        Value::Float4(x) => FnKeyVal::Float4(x.to_bits()),
        Value::Float(x) => FnKeyVal::Float(x.to_bits()),
        Value::Numeric(n) => FnKeyVal::Numeric {
            unscaled: n.unscaled,
            scale: n.scale,
            dscale: n.dscale,
            special: match n.special {
                NumericSpecial::Finite => 0,
                NumericSpecial::NaN => 1,
                NumericSpecial::PosInf => 2,
                NumericSpecial::NegInf => 3,
            },
            big: n.big.clone(),
        },
        Value::Text(s) => FnKeyVal::Text(s.to_string()),
        Value::Jsonb(s) => FnKeyVal::Jsonb(s.to_string()), // v1.83
        Value::Xml(s) => FnKeyVal::Xml(s.to_string()),     // v2.42
        Value::Jsonpath(s) => FnKeyVal::Jsonpath(s.to_string()), // v1.85
        Value::Range(r) => FnKeyVal::Range(super::ranges::range_to_text(r)), // v1.88
        Value::Multirange(m) => FnKeyVal::Multirange(super::ranges::multirange_to_text(m)),
        Value::TsVector(v) => FnKeyVal::TsVector(super::tsearch::tsvector_to_text(v)),
        Value::TsQuery(q) => FnKeyVal::TsQuery(super::tsearch::tsquery_to_text(q)),
        Value::BpChar(s) => FnKeyVal::BpChar(s.to_string()),
        Value::SingleChar(c) => FnKeyVal::SingleChar(*c),
        Value::Bool(b) => FnKeyVal::Bool(*b),
        Value::Date(d) => FnKeyVal::Date(*d),
        Value::Timestamp(t) => FnKeyVal::Timestamp(*t),
        Value::Timestamptz(t) => FnKeyVal::Timestamptz(*t),
        Value::Time(t) => FnKeyVal::Time(*t), // v1.86
        Value::TimeTz(t, o) => FnKeyVal::TimeTz(*t, *o), // v1.86
        Value::Interval(iv) => FnKeyVal::Interval {
            months: iv.months,
            days: iv.days,
            micros: iv.micros,
        },
        Value::Bytea(b) => FnKeyVal::Bytea(b.clone()),
        // v1.39
        Value::BitString(b) => FnKeyVal::BitString {
            bitlen: b.bitlen,
            bytes: b.bytes.clone(),
        },
        Value::Uuid(u) => FnKeyVal::Uuid(*u),
        Value::PgLsn(l) => FnKeyVal::PgLsn(*l),
        Value::Tid(b, o) => FnKeyVal::Tid(*b, *o), // v1.40
        Value::Record(fields) => FnKeyVal::Record(
            fields
                .iter()
                .map(|(n, fv)| (n.clone(), fn_key_val(fv)))
                .collect(),
        ),
        Value::Array(a) => FnKeyVal::Array {
            elem: a.elem as u8,
            dims: a.dims.clone(),
            lower: a.lower.clone(),
            elems: a.elems.iter().map(fn_key_val).collect(),
        },
        Value::Null => FnKeyVal::Null,
    }
}

/// v1.36: behaviorally-volatile builtins in this engine: repeated
/// evaluation with identical arguments can return different values.
/// Hoisted from `expr_is_volatile` (v1.22) so the IMMUTABLE-fold body
/// scan shares the single canonical list; the nested definition there
/// now calls this (no behavior change).
pub(crate) fn volatile_builtin(name: &str) -> bool {
    matches!(
        name,
        "nextval"
            | "currval"
            | "setval"
            | "lastval"
            | "random"
            | "setseed"
            | "now"
            | "current_timestamp"
            | "clock_timestamp"
            | "statement_timestamp"
            | "transaction_timestamp"
            | "current_date"
    )
}

/// v1.54: PG19-volatility for CTE inlining (`SS_process_ctes` /
/// `contain_volatile_functions`, subselect.c). PG's catalog marks
/// `now()`, `current_timestamp`, `statement_timestamp`,
/// `transaction_timestamp`, and `current_date` STABLE — they do NOT
/// block inlining (corpus target `stable-inline`). Only true
/// volatiles (`random`, `nextval`, ..., `clock_timestamp`) do. This is
/// deliberately narrower than rustgres's `volatile_builtin` (which
/// also blocks IMMUTABLE const-folding); do not unify them.
pub(crate) fn pg_volatile_builtin(name: &str) -> bool {
    matches!(
        name,
        "nextval" | "currval" | "setval" | "lastval" | "random" | "setseed" | "clock_timestamp"
    )
}

/// v1.54: does this statement contain a PG-volatile function call
/// anywhere (items, quals, FROM, CTE bodies, subqueries)? Gate for
/// CTE inlining — PG's `contain_volatile_functions` check.
pub(crate) fn stmt_has_pg_volatile(s: &SelectStmt) -> bool {
    let mut found = false;
    walk_stmt_exprs(s, &mut |e| {
        if found {
            return;
        }
        if let Expr::Func { name, .. } = e {
            if pg_volatile_builtin(name) {
                found = true;
            }
        }
    });
    found
}

/// v1.54: does this statement contain a data-modifying CTE anywhere?
/// Gate for CTE inlining — PG's `contain_dml` check.
pub(crate) fn stmt_has_dml(s: &SelectStmt) -> bool {
    fn fi_has_dml(fi: &FromItem) -> bool {
        match fi {
            FromItem::Derived { sub, .. } => stmt_has_dml(sub),
            FromItem::Join { left, right, .. } => fi_has_dml(left) || fi_has_dml(right),
            FromItem::Table { .. } | FromItem::Values { .. } | FromItem::Function { .. } => false,
        }
    }
    s.with.iter().any(|c| match &c.body {
        CteBody::Simple(b) => stmt_has_dml(b),
        CteBody::Union { left, right, .. } => stmt_has_dml(left) || stmt_has_dml(right),
        CteBody::Dml(_) => true,
    }) || s.from.iter().any(fi_has_dml)
        || s.set_op.as_ref().is_some_and(|op| {
            stmt_has_dml(&op.left) || op.chain.iter().any(|b| stmt_has_dml(&b.right))
        })
}

/// v1.54: can this CTE be inlined by `inline_cte_refs`? Mirrors PG19's
/// `inline_cte` gates (subselect.c:1139): not recursive, not
/// `AS MATERIALIZED`, simple SELECT body, no DML, no PG-volatile
/// functions. The single-reference requirement is checked separately
/// (`count_cte_refs`); multi-ref CTEs never inline here — stricter
/// than PG's `AS NOT MATERIALIZED` exception, untestable in the
/// corpus (test 7's oracle is unmatchable anyway).
pub(crate) fn cte_inlineable(cte: &CteDef) -> bool {
    // `WITH RECURSIVE` marks every CTE recursive (parser) — PG's
    // `SS_process_ctes` skips those.
    if cte.recursive {
        return false;
    }
    if cte.materialized == CteMaterialize::Materialized {
        return false;
    }
    let body = match &cte.body {
        CteBody::Simple(b) => b,
        _ => return false,
    };
    if stmt_has_dml(body) {
        return false;
    }
    if stmt_has_pg_volatile(body) {
        return false;
    }
    true
}

/// v1.54: scope-aware CTE reference visitor for inlining. Calls
/// `visit` for every `FromItem::Table{name}` with whether it binds to
/// the target CTE. `target_idx` is `Some(i)` when the target is
/// `stmt.with[i]` at the current level, `None` when it comes from an
/// outer level. Shadowing follows PG's `ctelevelsup` rule: an inner
/// `WITH name` rebinds the name (and a target is only visible in
/// sibling CTE bodies defined AFTER it).
pub(crate) fn visit_cte_refs(
    stmt: &SelectStmt,
    target_name: &str,
    target_idx: Option<usize>,
    sees_target: bool,
    visit: &mut impl FnMut(bool),
) {
    // Outer-level target shadowed by this level's WITH.
    let sees = if target_idx.is_none() && stmt.with.iter().any(|c| c.name == target_name) {
        false
    } else {
        sees_target
    };
    for fi in &stmt.from {
        visit_cte_refs_from(fi, target_name, target_idx, sees, visit);
    }
    for (j, cte) in stmt.with.iter().enumerate() {
        let s = match target_idx {
            Some(i) => sees && j > i,
            None => sees,
        };
        match &cte.body {
            CteBody::Simple(body) => visit_cte_refs(body, target_name, None, s, visit),
            CteBody::Union { left, right, .. } => {
                visit_cte_refs(left, target_name, None, s, visit);
                visit_cte_refs(right, target_name, None, s, visit);
            }
            CteBody::Dml(_) => {}
        }
    }
    if let Some(op) = &stmt.set_op {
        visit_cte_refs(&op.left, target_name, target_idx, sees, visit);
        for b in &op.chain {
            visit_cte_refs(&b.right, target_name, target_idx, sees, visit);
        }
    }
}

pub(crate) fn visit_cte_refs_from(
    fi: &FromItem,
    target_name: &str,
    target_idx: Option<usize>,
    sees_target: bool,
    visit: &mut impl FnMut(bool),
) {
    match fi {
        FromItem::Table { name, .. } => visit(sees_target && name == target_name),
        FromItem::Derived { sub, .. } => visit_cte_refs(sub, target_name, None, sees_target, visit),
        FromItem::Join { left, right, .. } => {
            visit_cte_refs_from(left, target_name, target_idx, sees_target, visit);
            visit_cte_refs_from(right, target_name, target_idx, sees_target, visit);
        }
        FromItem::Values { .. } | FromItem::Function { .. } => {}
    }
}

/// v1.54: count `FromItem::Table{target_name}` refs in `stmt`'s subtree
/// that bind to `stmt.with[target_idx]`.
pub(crate) fn count_cte_refs(stmt: &SelectStmt, target_name: &str, target_idx: usize) -> usize {
    let mut n = 0;
    visit_cte_refs(stmt, target_name, Some(target_idx), true, &mut |binds| {
        if binds {
            n += 1;
        }
    });
    n
}

/// v1.54: replace the `FromItem::Table` refs binding to the target CTE
/// with a clone of `replacement`. Mirrors `visit_cte_refs`'s scope
/// logic. Returns the number replaced.
pub(crate) fn replace_cte_refs(
    stmt: &mut SelectStmt,
    target_name: &str,
    target_idx: Option<usize>,
    sees_target: bool,
    replacement: &FromItem,
) -> usize {
    let sees = if target_idx.is_none() && stmt.with.iter().any(|c| c.name == target_name) {
        false
    } else {
        sees_target
    };
    let mut n = 0;
    for fi in &mut stmt.from {
        n += replace_cte_refs_from(fi, target_name, target_idx, sees, replacement);
    }
    for (j, cte) in stmt.with.iter_mut().enumerate() {
        let s = match target_idx {
            Some(i) => sees && j > i,
            None => sees,
        };
        match &mut cte.body {
            CteBody::Simple(body) => n += replace_cte_refs(body, target_name, None, s, replacement),
            CteBody::Union { left, right, .. } => {
                n += replace_cte_refs(left, target_name, None, s, replacement);
                n += replace_cte_refs(right, target_name, None, s, replacement);
            }
            CteBody::Dml(_) => {}
        }
    }
    if let Some(op) = &mut stmt.set_op {
        n += replace_cte_refs(&mut op.left, target_name, target_idx, sees, replacement);
        for b in &mut op.chain {
            n += replace_cte_refs(&mut b.right, target_name, target_idx, sees, replacement);
        }
    }
    n
}

pub(crate) fn replace_cte_refs_from(
    fi: &mut FromItem,
    target_name: &str,
    target_idx: Option<usize>,
    sees_target: bool,
    replacement: &FromItem,
) -> usize {
    match fi {
        FromItem::Table { name, .. } => {
            if sees_target && name == target_name {
                *fi = replacement.clone();
                1
            } else {
                0
            }
        }
        FromItem::Derived { sub, .. } => {
            replace_cte_refs(sub, target_name, None, sees_target, replacement)
        }
        FromItem::Join { left, right, .. } => {
            replace_cte_refs_from(left, target_name, target_idx, sees_target, replacement)
                + replace_cte_refs_from(right, target_name, target_idx, sees_target, replacement)
        }
        FromItem::Values { .. } | FromItem::Function { .. } => 0,
    }
}

/// v1.54: PG19 `SS_process_ctes` (subselect.c) as an AST rewrite —
/// inline simple non-recursive CTEs BEFORE `pull_up_simple_subqueries`
/// (PG's planner order). A CTE inlines iff `cte_inlineable` holds and
/// exactly one `FromItem::Table` binds to it; the ref becomes
/// `FromItem::Derived{ body }` and the CTE leaves `with`, so the
/// existing pullup flattens it. Runs top-down (this level first, then
/// recurses into subqueries and CTE bodies), to a fixpoint at each
/// level (each inlining shrinks `with`, so it terminates).
pub(crate) fn inline_cte_refs(stmt: &SelectStmt) -> SelectStmt {
    let mut out = stmt.clone();
    loop {
        let mut progressed = false;
        let mut i = 0;
        while i < out.with.len() {
            let cte = out.with[i].clone();
            if !cte_inlineable(&cte) {
                i += 1;
                continue;
            }
            if count_cte_refs(&out, &cte.name, i) != 1 {
                i += 1;
                continue;
            }
            let body = match &cte.body {
                CteBody::Simple(b) => b.clone(),
                _ => {
                    i += 1;
                    continue;
                }
            };
            let replacement = FromItem::Derived {
                sub: Box::new(body),
                alias: cte.name.clone(),
                col_aliases: cte.col_aliases.clone(),
                lateral: false,
            };
            let replaced = replace_cte_refs(&mut out, &cte.name, Some(i), true, &replacement);
            if replaced != 1 {
                // Count/replace disagree — never inline (safety).
                i += 1;
                continue;
            }
            out.with.remove(i);
            progressed = true;
            break;
        }
        if !progressed {
            break;
        }
    }
    for fi in &mut out.from {
        inline_cte_refs_from(fi);
    }
    for cte in &mut out.with {
        match &mut cte.body {
            CteBody::Simple(body) => *body = inline_cte_refs(body),
            CteBody::Union { left, right, .. } => {
                **left = inline_cte_refs(left);
                **right = inline_cte_refs(right);
            }
            CteBody::Dml(_) => {}
        }
    }
    if let Some(op) = &mut out.set_op {
        *op.left = inline_cte_refs(&op.left);
        for b in &mut op.chain {
            *b.right = inline_cte_refs(&b.right);
        }
    }
    out
}

pub(crate) fn inline_cte_refs_from(fi: &mut FromItem) {
    match fi {
        FromItem::Derived { sub, .. } => **sub = inline_cte_refs(sub),
        FromItem::Join { left, right, .. } => {
            inline_cte_refs_from(left);
            inline_cte_refs_from(right);
        }
        FromItem::Table { .. } | FromItem::Values { .. } | FromItem::Function { .. } => {}
    }
}

/// v1.36: does this expression read per-row query state? Column and
/// whole-row references, already-resolved column positions,
/// parameters, subqueries (which may correlate), aggregates, and
/// window functions all vary row to row (or level to level), so an
/// argument expression mentioning any of them is not a constant for
/// IMMUTABLE folding — PG19's `evaluate_function` only folds when
/// every argument is a Const node.
pub(crate) fn expr_mentions_row_input(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |sub| {
        if found {
            return;
        }
        match sub {
            Expr::Column { .. }
            | Expr::ResolvedCol { .. }
            | Expr::WholeRow { .. }
            | Expr::Param(_)
            | Expr::ScalarSub(_)
            | Expr::JsonArraySubq { .. }
            | Expr::ArraySubquery(_)
            | Expr::InSub { .. }
            | Expr::Exists { .. }
            | Expr::Quantified { .. }
            | Expr::Agg { .. }
            | Expr::WithinGroup { .. }
            | Expr::Window { .. } => {
                found = true;
            }
            _ => {}
        }
    });
    found
}

/// v1.36: PG19 `evaluate_function` folds a call only when every
/// argument is a Const node. The engine's looser-but-sound analogue:
/// no per-row input and no volatile subexpression anywhere inside (a
/// STABLE call of constants is statement-constant by contract, hence
/// foldable; VOLATILE never is).
pub(crate) fn expr_is_row_const(db: &Database, e: &Expr) -> bool {
    !expr_mentions_row_input(e) && !expr_is_volatile(db, e)
}

/// v1.36: visit every expression in a SELECT statement, including the
/// positions `walk_select` skips (FROM items, CTE bodies, set-operation
/// branches): the IMMUTABLE-fold body scan must see column references
/// wherever they hide.
pub(crate) fn walk_stmt_exprs(s: &SelectStmt, f: &mut impl FnMut(&Expr)) {
    for cte in &s.with {
        match &cte.body {
            CteBody::Simple(body) => walk_stmt_exprs(body, f),
            CteBody::Union { left, right, .. } => {
                walk_stmt_exprs(left, f);
                walk_stmt_exprs(right, f);
            }
            // v1.39: a data-modifying CTE body is a separate statement
            // (run via execute_inner when materialized); the fold scan
            // does not descend into it (fail-open, per the fn docs).
            CteBody::Dml(_) => {}
        }
    }
    for d in &s.distinct_on {
        walk_expr(d, f);
    }
    for item in &s.items {
        if let SelectItem::Expr { expr, .. } = item {
            walk_expr(expr, f);
        }
    }
    for fi in &s.from {
        walk_from_item_exprs(fi, f);
    }
    if let Some(w) = &s.where_ {
        walk_expr(w, f);
    }
    for g in s.group_by.iter().flatten() {
        walk_expr(g, f);
    }
    if let Some(h) = &s.having {
        walk_expr(h, f);
    }
    for t in &s.order_by {
        walk_expr(&t.expr, f);
    }
    if let Some(op) = &s.set_op {
        walk_stmt_exprs(&op.left, f);
        for b in &op.chain {
            walk_stmt_exprs(&b.right, f);
        }
        for t in &op.order_by {
            walk_expr(&t.expr, f);
        }
    }
    // LIMIT / OFFSET are plain `Option<i64>` — no expressions to visit.
}

/// v1.36: FROM-item half of `walk_stmt_exprs`.
pub(crate) fn walk_from_item_exprs(fi: &FromItem, f: &mut impl FnMut(&Expr)) {
    match fi {
        FromItem::Table { .. } => {}
        FromItem::Derived { sub, .. } => walk_stmt_exprs(sub, f),
        FromItem::Values { rows, .. } => {
            for r in rows {
                for e in r {
                    walk_expr(e, f);
                }
            }
        }
        FromItem::Function { args, .. } => {
            for a in args {
                walk_expr(a, f);
            }
        }
        FromItem::Join {
            left, right, on, ..
        } => {
            walk_from_item_exprs(left, f);
            walk_from_item_exprs(right, f);
            if let Some(o) = on {
                walk_expr(o, f);
            }
        }
    }
}

/// v1.37: visit every FROM item of one SELECT statement: this level's
/// FROM list, CTE bodies, and set-operation branches. Scalar-subquery
/// expressions are NOT descended into — `select_foldable` recurses into
/// those explicitly, so each level's FROM items are checked exactly
/// once per level.
pub(crate) fn walk_stmt_from_items(s: &SelectStmt, f: &mut impl FnMut(&FromItem)) {
    fn walk_fi(fi: &FromItem, f: &mut impl FnMut(&FromItem)) {
        f(fi);
        match fi {
            FromItem::Derived { sub, .. } => walk_stmt_from_items(sub, f),
            FromItem::Join { left, right, .. } => {
                walk_fi(left, f);
                walk_fi(right, f);
            }
            FromItem::Table { .. } | FromItem::Values { .. } | FromItem::Function { .. } => {}
        }
    }
    for cte in &s.with {
        match &cte.body {
            CteBody::Simple(body) => walk_stmt_from_items(body, f),
            CteBody::Union { left, right, .. } => {
                walk_stmt_from_items(left, f);
                walk_stmt_from_items(right, f);
            }
            // v1.39: see above — the DML body is a separate statement.
            CteBody::Dml(_) => {}
        }
    }
    for fi in &s.from {
        walk_fi(fi, f);
    }
    if let Some(op) = &s.set_op {
        walk_stmt_from_items(&op.left, f);
        for b in &op.chain {
            walk_stmt_from_items(&b.right, f);
        }
    }
}

/// v1.37: does this SELECT (one body level; subqueries get their own
/// `select_foldable` call) name a relation that a caller-visible CTE
/// shadows? FROM resolves CTE-first (CTE, then information_schema,
/// then view, then table — see `subplan_inner_is_base_table`), so such
/// a name reads caller state, which can differ per call site within
/// one statement (a caller CTE shadowing a catalog table name). The
/// v1.36 value cache is keyed by (name, arg values) and shared across
/// call sites, so folding here would leak one site's value into
/// another's — fail open. Body-local CTEs and catalog tables/views
/// never match the caller's CTE list and keep folding.
pub(crate) fn select_refs_caller_cte(sel: &SelectStmt, ctes: &[Rc<CteBinding>]) -> bool {
    let mut found = false;
    walk_stmt_from_items(sel, &mut |fi| {
        if found {
            return;
        }
        if let FromItem::Table { name, .. } = fi {
            if ctes.iter().any(|c| c.name == *name) {
                found = true;
            }
        }
    });
    found
}

/// v1.36: can calls to this SQL function be constant-folded within the
/// current statement (PG19 `evaluate_function`,
/// optimizer/util/clauses.c:5205)? Every condition must hold; anything
/// else fails open to today's per-row execution.
///
/// * SQL language, IMMUTABLE volatility, scalar result, parsed body
///   present, no plpgsql body. (STABLE folds only in PG's estimation
///   mode — never in normal planning — and VOLATILE never folds.)
/// * Every body statement is a SELECT. DML bodies stay per-row: their
///   write-log effects are row-count-dependent, and PG19 performs no
///   volatility-vs-body validation at CREATE either, so failing open
///   is the faithful mirror.
/// * No volatile calls anywhere in the body — no volatile builtin, no
///   set-returning builtin in scalar position, no VOLATILE-marked user
///   function (checked transitively, cycle-guarded) — so the body is
///   deterministic under the statement's fixed snapshot.
/// * No reference to the caller's query level: every `Column` is
///   probed with `resolve_col` against the call-site scopes and every
///   `WholeRow` qualifier against the scopes' schemas; resolving there
///   names caller row state, which varies per row. (rustgres lets SQL
///   bodies see caller scopes; PG19 rejects such bodies at CREATE, so
///   PG has no equivalent case.)
/// * Every call-site argument is row-constant (`expr_is_row_const`):
///   PG folds only all-Const argument lists.
/// * v1.37: no body relation name is shadowed by a caller-visible CTE
///   (`select_refs_caller_cte`): FROM resolves CTE-first, so such a
///   name reads caller state that can differ per call site — the
///   per-statement cache would leak one site's value into another's.
pub(crate) fn immutable_fold_eligible(
    db: &Database,
    scopes: &[Scope],
    args: &[Expr],
    fdef: &crate::storage::FuncDef,
    ctes: &[Rc<CteBinding>],
) -> bool {
    if fdef.lang != crate::sql::FuncLang::Sql
        || fdef.volatility != crate::sql::FuncVolatility::Immutable
        || fdef.returns_set
        || fdef.plpgsql.is_some()
    {
        return false;
    }
    let body = match fdef.parsed.as_ref() {
        Some(b) => b,
        None => return false,
    };
    if !args.iter().all(|a| expr_is_row_const(db, a)) {
        return false;
    }
    let mut visiting: Vec<(String, Vec<String>)> = Vec::new();
    sql_body_foldable(db, scopes, fdef, body, &mut visiting, 0, ctes)
}

/// v1.36: body half of `immutable_fold_eligible`, recursed into
/// IMMUTABLE/STABLE callees. `visiting` guards direct and mutual
/// recursion (a recursive body is never folded); `depth` bounds
/// pathological catalog chains.
pub(crate) fn sql_body_foldable(
    db: &Database,
    scopes: &[Scope],
    fdef: &crate::storage::FuncDef,
    body: &[Stmt],
    visiting: &mut Vec<(String, Vec<String>)>,
    depth: usize,
    ctes: &[Rc<CteBinding>],
) -> bool {
    if depth > 8 {
        return false;
    }
    let id = (fdef.name.clone(), fdef.arg_types.clone());
    if visiting.contains(&id) {
        return false;
    }
    visiting.push(id);
    let ok = body.iter().all(|s| match s {
        Stmt::Select(sel) => select_foldable(db, scopes, sel, visiting, depth, ctes),
        // v1.36: DML bodies never fold (see `immutable_fold_eligible`).
        _ => false,
    });
    visiting.pop();
    ok
}

/// v1.36: one SELECT statement of a fold-candidate body: every
/// expression must be free of volatile calls and caller-level
/// references. User-defined operators (and the quantified/array-ANY
/// forms that resolve one at runtime) are rejected outright — their
/// procedure's volatility is invisible to static inspection.
/// Subqueries get the full statement check recursively
/// (`walk_expr`'s `walk_select` descent skips their FROM items, CTEs,
/// and set-operation branches, so the explicit recursion here — not
/// the incidental descent — is what covers them; re-visits are
/// harmless to the monotonic flag).
pub(crate) fn select_foldable(
    db: &Database,
    scopes: &[Scope],
    sel: &SelectStmt,
    visiting: &mut Vec<(String, Vec<String>)>,
    depth: usize,
    ctes: &[Rc<CteBinding>],
) -> bool {
    // v1.37: a body relation name shadowed by a caller-visible CTE
    // reads per-call-site caller state — never fold (fail open).
    if select_refs_caller_cte(sel, ctes) {
        return false;
    }
    let mut ok = true;
    walk_stmt_exprs(sel, &mut |e| {
        if !ok {
            return;
        }
        match e {
            Expr::Func { name, args } => {
                if volatile_builtin(name) || is_builtin_srf(name) {
                    ok = false;
                    return;
                }
                // v1.36: the hidden `__any_all_array` builtin carries
                // its operator as a text argument; a `user:`-prefixed
                // operator resolves its (possibly VOLATILE) procedure
                // at runtime, invisibly to static inspection.
                if name.as_str() == "__any_all_array"
                    && args.iter().any(
                        |a| matches!(a, Expr::Literal(Literal::Text(s)) if s.starts_with("user:")),
                    )
                {
                    ok = false;
                    return;
                }
                if let Some(overloads) = db.functions.get(name) {
                    for cand in overloads {
                        // v2.12: mode-aware arity (input args /
                        // variadic), like the call paths.
                        if !crate::exec::argc_matches(cand, args.len()) {
                            continue;
                        }
                        // A VOLATILE callee makes the body
                        // non-deterministic; anything else must itself
                        // be fold-safe (transitive check, cycle-guarded).
                        // Unknown names/arities fail deterministic
                        // catalog errors (42883) identically on every
                        // call, so they are fold-safe.
                        if cand.volatility == crate::sql::FuncVolatility::Volatile {
                            ok = false;
                            return;
                        }
                        let cbody = match cand.parsed.as_ref() {
                            Some(b) => b,
                            None => continue,
                        };
                        if cand.lang != crate::sql::FuncLang::Sql
                            || cand.returns_set
                            || cand.plpgsql.is_some()
                            || !sql_body_foldable(
                                db,
                                scopes,
                                cand,
                                cbody,
                                visiting,
                                depth + 1,
                                ctes,
                            )
                        {
                            ok = false;
                            return;
                        }
                    }
                }
            }
            Expr::ScalarSub(sub) | Expr::ArraySubquery(sub) | Expr::Exists { sub, .. } => {
                if !select_foldable(db, scopes, sub, visiting, depth, ctes) {
                    ok = false;
                }
            }
            Expr::JsonArraySubq { query, .. } => {
                if !select_foldable(db, scopes, query, visiting, depth, ctes) {
                    ok = false;
                }
            }
            Expr::InSub { sub, .. } => {
                if !select_foldable(db, scopes, sub, visiting, depth, ctes) {
                    ok = false;
                }
            }
            Expr::Quantified { op, sub, .. } => {
                // v1.36: a user-defined quantified operator resolves
                // its (possibly VOLATILE) procedure at runtime.
                if matches!(op, QuantOp::User(_)) {
                    ok = false;
                    return;
                }
                if !select_foldable(db, scopes, sub, visiting, depth, ctes) {
                    ok = false;
                }
            }
            // v1.36: user-defined operators resolve their procedure
            // from the operand types at runtime (`eval_user_op`), so a
            // VOLATILE procedure is invisible to static inspection —
            // fail open.
            Expr::UserOp { .. } => {
                ok = false;
            }
            Expr::Column { table, name } => {
                // Resolving against the call-site scopes means this
                // reference names caller row state (correlation); the
                // body is not row-independent. Anything else — the
                // body's own FROM, or a deterministic 42703 — is fine.
                if resolve_col(scopes, table.as_deref(), name).is_ok() {
                    ok = false;
                }
            }
            Expr::WholeRow { qual } => {
                if scopes
                    .iter()
                    .any(|sc| sc.schema.iter().any(|c| c.qual == *qual))
                {
                    ok = false;
                }
            }
            // `ResolvedCol` never occurs in stored parses (it is built
            // per execution); seeing one means this AST did not come
            // from the catalog — refuse to reason about it.
            Expr::ResolvedCol { .. } => {
                ok = false;
            }
            // `Param` is the function's own argument (replaced by
            // `subst_params` before the body runs); aggregates, window
            // calls, and operators are walked into node by node above.
            _ => {}
        }
    });
    ok
}

/// v1.33: statement write context, threaded through `Q` so SQL
/// function bodies can execute DML. PG19 `fmgr_sql`
/// (executor/functions.c) runs *every* body statement — including
/// INSERT/UPDATE/DELETE — in the caller's transaction, but the body
/// executor only carries `&mut Q`, so the statement's write log and
/// write-path parameters ride along on `Q`. The `&mut` reborrow —
/// never `Rc<RefCell>` — keeps nested function DML (a DML-bodied
/// function called while evaluating another function body's DML
/// statement) sound: reborrows nest linearly, so write order is
/// preserved and no runtime borrow panic is possible.
pub(crate) struct QWrite<'a> {
    pub(crate) writes: &'a mut Vec<WriteOp>,
    pub(crate) write_xid: u64,
    pub(crate) level: crate::sql::IsolationLevel,
    pub(crate) default_toast_compression: crate::storage::ToastCompression,
}

impl<'a> QWrite<'a> {
    /// Reborrow for a child query level.
    pub(crate) fn reborrow(&mut self) -> QWrite<'_> {
        QWrite {
            writes: &mut *self.writes,
            write_xid: self.write_xid,
            level: self.level,
            default_toast_compression: self.default_toast_compression,
        }
    }
}

/// v1.33: build the statement write context from the statement
/// context (statement entry points). Takes the individual fields —
/// NOT `&mut StmtCtx` — so the mutable borrow covers only
/// `ctx.writes` and the caller's other `ctx` fields (`own`,
/// `session`, `role`, ...) stay usable while the `Q` is alive.
pub(crate) fn qwrite_from_ctx<'a>(
    writes: &'a mut Vec<WriteOp>,
    write_xid: u64,
    level: IsolationLevel,
    default_toast_compression: crate::storage::ToastCompression,
) -> QWrite<'a> {
    QWrite {
        writes,
        write_xid,
        level,
        default_toast_compression,
    }
}

/// v0.10: a materialized Common Table Expression: name, output schema and
/// rows. Recursive CTEs hold the fixpoint result.
#[derive(Clone, Debug)]
pub(crate) struct CteBinding {
    pub(crate) name: String,
    pub(crate) schema: Vec<QCol>,
    pub(crate) rows: Vec<QRow>,
    /// v2.01: the body was a data-modifying CTE without RETURNING.
    /// PG19 executes such a CTE but raises 0A000 if it is REFERENCED
    /// (parse_relation.c addRangeTableEntryForCTE); the check lives
    /// at the FROM reference site, not at materialization.
    pub(crate) dml_no_returning: bool,
}

/// v0.10: window-function evaluation state for one query level.
/// `values[wid]` holds one value per input row (non-agg path) or per
/// group (agg path); `row` is the input row / group currently being
/// projected.
#[derive(Clone, Debug, Default)]
pub(crate) struct WindowCtx {
    pub(crate) values: Vec<Vec<Value>>,
    pub(crate) row: usize,
}

pub(crate) struct SelectOut {
    pub(crate) columns: Vec<(String, ColType)>,
    pub(crate) rows: Vec<Row>,
}

/// One projected output row mid-pipeline: projected cells, provenance for
/// FOR UPDATE, and (only when an ORDER BY may need it) the full
/// pre-projection cells.
pub(crate) struct OutRow {
    pub(crate) cells: Row,
    pub(crate) prov: Vec<RowProv>,
    pub(crate) full: Option<Row>,
    /// Precomputed ORDER BY keys. Aggregated queries fill this in during
    /// exec_agg, where group-level ORDER BY expressions (aggregates, GROUP
    /// BY columns not in the select list) can still be evaluated; plain
    /// queries compute keys later in apply_order.
    pub(crate) sort_keys: Option<Vec<Value>>,
    /// v0.10: pre-projection input row index, for ORDER BY terms that
    /// contain window functions (set only when the query uses windows).
    pub(crate) win_idx: Option<usize>,
    /// v1.28: per-row SRF bindings from plain-path ProjectSet fan-out,
    /// for ORDER BY terms that name an SRF call textually (PG19 evaluates
    /// ORDER BY after the ProjectSet). Empty for non-fanned rows.
    pub(crate) srf: Vec<(Expr, Value)>,
}

/// v0.10: `WITH [RECURSIVE] ...` — materialize every CTE of this query
/// level (in definition order, so later CTEs see earlier ones), run the
/// inner query, then pop the bindings. The bindings live on the shared
/// query context, so nested subqueries, derived tables and views see them
/// too; sibling and outer levels are unaffected after the pop.
/// v0.95: PG19 degenerate grouping — a HAVING clause with no GROUP BY
/// and no aggregates anywhere. The FROM/WHERE is not evaluated (PG19
/// planner's `is_degenerate_grouping`); the query produces a single
/// group iff HAVING is true.
pub(crate) fn is_degenerate_grouping(stmt: &SelectStmt) -> bool {
    if stmt.having.is_none() || !stmt.group_by.is_empty() {
        return false;
    }
    let has_agg = stmt
        .items
        .iter()
        .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_agg(expr)))
        || stmt.order_by.iter().any(|o| contains_agg(&o.expr))
        || stmt.distinct_on.iter().any(|e| contains_agg(e))
        || stmt.having.as_ref().is_some_and(contains_agg);
    !has_agg
}

pub(crate) fn run_select(
    q: &mut Q,
    stmt: &SelectStmt,
    outer: &[Scope],
) -> Result<SelectOut, ExecError> {
    // v1.22: plan-time CASE constant folding (PG19 `eval_const_expressions`).
    // Runs before anything else at each query level; subqueries and CTE
    // bodies get their own call via recursion. Gated on `contains_case`
    // so queries without CASE pay only a single cheap walk.
    if contains_case(stmt) {
        const_fold_check(q, stmt)?;
    }
    // v2.21: collation derivation/conflict validation for this
    // query level (PG19 parse_collate.c). Pure validation: raises
    // 42704/42804/42P21/42P22/0A000 where PG's analysis would.
    {
        let cctx = crate::exec::collate::CollCtx {
            eng: &*q.eng,
            snap: q.snap,
            own: q.own,
            session: q.session,
        };
        crate::exec::collate::validate_select_collations(&cctx, stmt, outer)?;
        // v2.22: SQL/JSON DEFAULT behavior checks (form, column
        // references, collation vs RETURNING).
        crate::exec::collate::validate_sqljson_defaults(&cctx, stmt)?;
    }
    let base = q.ctes.len();
    if !stmt.with.is_empty() {
        materialize_ctes(q, &stmt.with, outer)?;
    }
    // v0.44: set operations. The carrier's WITH is materialized above and
    // visible to every branch; each branch runs as its own query level
    // with its own privilege checks.
    if stmt.set_op.is_some() {
        let out = eval_set_op(q, stmt, outer);
        q.ctes.truncate(base);
        q.wctx = None;
        return out;
    }
    // v1.96: view-level SELECT privilege (PG: reading a view needs
    // SELECT on the view itself, checked as the role effective at
    // this level; the view's internals are checked as its owner
    // during expansion).
    check_view_privs(q, stmt)?;
    // v0.11: column privileges. Push this level's qualifier map, check
    // every column this level reads, then pop (balanced across view
    // expansion, which reuses `q`).
    q.priv_scopes.push(priv_scope_for(q, stmt));
    let chk = check_select_col_privs(q, stmt);
    q.priv_scopes.pop();
    chk?;
    let out = run_select_inner(q, stmt, outer);
    q.ctes.truncate(base);
    // v0.10: the window context is per query level; never leak it.
    q.wctx = None;
    out
}

/// v0.44: evaluate a set-operation (`UNION` / `INTERSECT` / `EXCEPT`)
/// carrier. The left branch is evaluated, then the chain is folded
/// left-to-right (equal-precedence operators are left-associative;
/// tighter `INTERSECT`s were nested during parsing). Column names come
/// from the leftmost branch; types are resolved per column and every
/// branch's rows are coerced to them. The root `ORDER BY` / `OFFSET` /
/// `LIMIT` apply to the combined result.
pub(crate) fn eval_set_op(
    q: &mut Q,
    stmt: &SelectStmt,
    outer: &[Scope],
) -> Result<SelectOut, ExecError> {
    let root = stmt
        .set_op
        .as_ref()
        .ok_or_else(|| exec_err("XX000", "eval_set_op called on a plain SELECT"))?;
    let mut acc = run_select(q, &root.left, outer)?;
    for b in &root.chain {
        let right = run_select(q, &b.right, outer)?;
        acc = combine_set_branches(q, b.op, b.all, acc, right)?;
    }
    apply_setop_tail(outer, root, acc)
}

/// v0.44: combine two branch results with one set operator.
pub(crate) fn combine_set_branches(
    q: &mut Q,
    op: SetOpKind,
    all: bool,
    left: SelectOut,
    right: SelectOut,
) -> Result<SelectOut, ExecError> {
    let op_name = match op {
        SetOpKind::Union => "UNION",
        SetOpKind::Intersect => "INTERSECT",
        SetOpKind::Except => "EXCEPT",
    };
    if left.columns.len() != right.columns.len() {
        return Err(exec_err(
            "42804",
            format!("each {op_name} query must have the same number of columns"),
        ));
    }
    // Resolve a common type per column; names come from the left branch.
    let mut out_cols: Vec<(String, ColType)> = Vec::with_capacity(left.columns.len());
    for (ci, ((lname, lty), (_, rty))) in left.columns.iter().zip(right.columns.iter()).enumerate()
    {
        let common = match common_supertype(op_name, lty, rty) {
            Ok(c) => c,
            Err(e) => {
                // v2.35: PG types a bare NULL literal `unknown`, which
                // coerces to the other branch's type. The engine types
                // it Text at describe time, so when unification fails
                // and one branch's column is entirely NULL values,
                // that branch is unconstrained: adopt the other type.
                let left_all_null = left
                    .rows
                    .iter()
                    .all(|r| matches!(r.get(ci), Some(Value::Null) | None));
                let right_all_null = right
                    .rows
                    .iter()
                    .all(|r| matches!(r.get(ci), Some(Value::Null) | None));
                if left_all_null && !right_all_null {
                    *rty
                } else if right_all_null && !left_all_null {
                    *lty
                } else {
                    return Err(e);
                }
            }
        };
        out_cols.push((lname.clone(), common));
    }
    // v2.48: a reg*-typed branch unified to oid carries its values
    // in TEXT form (the named casts produce Text); resolve the names
    // to OIDs through the catalog before the generic coercion, which
    // would otherwise try a numeric parse (foreign_key.sql's
    // pg_partition_tree(...) UNION ALL SELECT 'fk_notpartitioned_pk'
    // ::regclass inside the pg_trigger IN-subquery).
    let resolve_reg: Vec<bool> = out_cols
        .iter()
        .enumerate()
        .map(|(ci, (_, ty))| {
            *ty == ColType::Oid
                && (left.columns[ci].1 == ColType::Regclass
                    || right.columns[ci].1 == ColType::Regclass)
        })
        .collect();
    let resolve_rows = |q: &mut Q, rows: Vec<Row>| -> Result<Vec<Row>, ExecError> {
        if !resolve_reg.iter().any(|b| *b) {
            return Ok(rows);
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let mut cells = row.into_cells();
            for (ci, cell) in cells.iter_mut().enumerate() {
                if resolve_reg[ci] && matches!(cell, Value::Text(_) | Value::BpChar(_)) {
                    *cell = super::cast::eval_regclass_oid(q, cell)?;
                }
            }
            out.push(Row::new(cells));
        }
        Ok(out)
    };
    let left_rows = coerce_set_rows(resolve_rows(q, left.rows)?, &out_cols)?;
    let right_rows = coerce_set_rows(resolve_rows(q, right.rows)?, &out_cols)?;
    let rows = match op {
        SetOpKind::Union => {
            if all {
                let mut rows = left_rows;
                rows.extend(right_rows);
                rows
            } else {
                dedup_rows(left_rows.into_iter().chain(right_rows).collect())?
            }
        }
        SetOpKind::Intersect => {
            if all {
                intersect_all_rows(left_rows, right_rows)?
            } else {
                let right_keys: std::collections::HashSet<Vec<u8>> =
                    right_rows.iter().map(setop_row_key).collect();
                let mut filtered = Vec::new();
                for r in left_rows {
                    if right_keys.contains(&setop_row_key(&r)) {
                        filtered.push(r);
                    }
                }
                dedup_rows(filtered)?
            }
        }
        SetOpKind::Except => {
            if all {
                except_all_rows(left_rows, right_rows)?
            } else {
                let right_keys: std::collections::HashSet<Vec<u8>> =
                    right_rows.iter().map(setop_row_key).collect();
                let mut filtered = Vec::new();
                for r in left_rows {
                    if !right_keys.contains(&setop_row_key(&r)) {
                        filtered.push(r);
                    }
                }
                dedup_rows(filtered)?
            }
        }
    };
    Ok(SelectOut {
        columns: out_cols,
        rows,
    })
}

/// v0.44: numeric kind rank for set-operation type widening.
pub(crate) const fn setop_numeric_rank(t: ColType) -> Option<u8> {
    match t {
        ColType::SmallInt => Some(0),
        ColType::Int => Some(1),
        ColType::BigInt => Some(2),
        ColType::Float4 => Some(3),
        // v0.94: PG19 parity (parse_coerce.c select_common_type):
        // float8 is the PREFERRED type of the numeric category
        // (pg_type.dat typispreferred), numeric->float8 is an implicit
        // cast while float8->numeric is assignment-only, so float8
        // beats numeric in common-type resolution (CASE, UNION, ...).
        // The old order ranked numeric above float8, mistyping e.g.
        // `CASE ... THEN 'NaN'::float8 ... ELSE -0.0 END` as numeric.
        ColType::Numeric(..) => Some(4),
        ColType::Float => Some(5),
        _ => None,
    }
}

/// v0.44: character-family check for set-operation type resolution.
/// v0.57: `name` joins the family — PG's select_common_type(name, text)
/// is text (name+name is handled by the a == b fast path above).
pub(crate) const fn setop_is_char_family(t: ColType) -> bool {
    matches!(
        t,
        ColType::Text
            | ColType::Char(_)
            | ColType::Varchar(_)
            | ColType::SingleChar
            | ColType::Name
    )
}

/// v0.44: Postgres `select_common_type` for set operations, restricted to
/// the type pairs this engine can produce. Numeric kinds widen toward
/// `NUMERIC`; the character family resolves to `TEXT`; anything else
/// must match exactly.
pub(crate) fn common_supertype(
    op_name: &str,
    a: &ColType,
    b: &ColType,
) -> Result<ColType, ExecError> {
    if a == b {
        return Ok(*a);
    }
    // v1.11: arrays resolve by element type (PG19's select_common_type
    // recurses into the element types); e.g. integer[] + bigint[] is
    // bigint[]. array_elem_coltype never returns an array (ArrayElem is
    // flat), so the recursion terminates.
    if let (ColType::Array(ea), ColType::Array(eb)) = (a, b) {
        let common = common_supertype(op_name, &array_elem_coltype(*ea), &array_elem_coltype(*eb))?;
        return Ok(ColType::Array(ArrayElem::of(&common)));
    }
    if let (Some(ra), Some(rb)) = (setop_numeric_rank(*a), setop_numeric_rank(*b)) {
        // v0.94: ranks mirror setop_numeric_rank — float8 (rank 5) is
        // PG19's preferred numeric-category type and beats numeric.
        return Ok(match ra.max(rb) {
            0 => ColType::SmallInt,
            1 => ColType::Int,
            2 => ColType::BigInt,
            3 => ColType::Float4,
            4 => ColType::Numeric(None),
            _ => ColType::Float,
        });
    }
    if setop_is_char_family(*a) && setop_is_char_family(*b) {
        // PG resolves varchar/bpchar unions to text (typmod is dropped).
        return Ok(ColType::Text);
    }
    // v2.48: oid and regclass are the same underlying type in PG
    // (regclass is an alias rendering of oid); their common type is
    // oid (foreign_key.sql: pg_partition_tree relid UNION ALL a
    // regclass literal).
    if matches!(
        (a, b),
        (ColType::Oid, ColType::Regclass) | (ColType::Regclass, ColType::Oid)
    ) {
        return Ok(ColType::Oid);
    }
    Err(exec_err(
        "42804",
        format!("{op_name} types {a:?} and {b:?} cannot be matched"),
    ))
}

/// v0.55: resolve a CASE expression's result type — PG19's
/// `select_common_type` over all result arms plus ELSE. Untyped NULL
/// literals and unknown (text) literals do not constrain the common
/// type (PG coerces unknown literals to the resolved type); if every
/// arm is unknown the result is text.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn case_result_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
    whens: &[(Box<Expr>, Box<Expr>)],
    else_: &Option<Box<Expr>>,
) -> Result<ColType, ExecError> {
    fn unknown(e: &Expr) -> bool {
        matches!(
            e,
            Expr::Literal(Literal::Null) | Expr::Literal(Literal::Text(_))
        )
    }
    let mut acc: Option<ColType> = None;
    let mut arms: Vec<&Expr> = Vec::with_capacity(whens.len() + 1);
    for (_, r) in whens {
        arms.push(r);
    }
    if let Some(e) = else_.as_deref() {
        arms.push(e);
    }
    for e in arms {
        if unknown(e) {
            continue;
        }
        // v2.51: result arms may reference correlated (outer) columns
        // — pass the outer schemas through (was hardcoded `&[]`,
        // which made `(SELECT CASE WHEN ... THEN outer_col END)`
        // fail 42703 at describe time).
        let t = expr_type(eng, snap, own, session, schemas, outer, ctes, e)?;
        acc = Some(match acc {
            Some(a) => common_supertype("CASE", &a, &t)?,
            None => t,
        });
    }
    Ok(acc.unwrap_or(ColType::Text))
}

/// v0.44: coerce every cell of each row to the resolved output types
/// (reuses the INSERT/UPDATE coercion rules).
pub(crate) fn coerce_set_rows(
    rows: Vec<Row>,
    out_cols: &[(String, ColType)],
) -> Result<Vec<Row>, ExecError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let cells_in = row.into_cells();
        let mut cells = Vec::with_capacity(out_cols.len());
        for (cell, (name, ty)) in cells_in.into_iter().zip(out_cols.iter()) {
            cells.push(coerce_value(cell, ty, name)?);
        }
        out.push(Row::new(cells));
    }
    Ok(out)
}

/// v0.44: canonical key for a set-operation row. Uses `value_key` for
/// most types, but normalizes `Numeric` by stripping trailing zeros so
/// that `1.0` and `1.00` (equal by `compare_values`) get the same key.
pub(crate) fn setop_row_key(row: &Row) -> Vec<u8> {
    let mut out = Vec::new();
    for v in row.iter() {
        match v {
            Value::Numeric(n) if n.special == crate::storage::NumericSpecial::Finite => {
                // v0.63: big-mantissa aware — the key is the normalized
                // (sign, scale, magnitude bytes).
                let (unscaled, scale) = if n.is_big() {
                    (n.unscaled, n.scale)
                } else {
                    let mut unscaled = n.unscaled;
                    let mut scale = n.scale;
                    while scale > 0 && unscaled % 10 == 0 {
                        unscaled /= 10;
                        scale -= 1;
                    }
                    (unscaled, scale)
                };
                out.push(8);
                out.extend_from_slice(&unscaled.to_be_bytes());
                out.extend_from_slice(&scale.to_be_bytes());
                if n.is_big() {
                    // Big values are already normalized; unscaled holds
                    // the sign, so append the exact magnitude bytes.
                    let mag = n.mag();
                    out.extend_from_slice(&(mag.decimal_digits()).to_be_bytes());
                    out.extend_from_slice(mag.to_decimal_string().as_bytes());
                }
            }
            _ => value_key(v, &mut out),
        }
    }
    out
}

/// v0.44: remove duplicate rows, keeping first-occurrence order.
/// Uses a HashSet of canonical keys for O(n) performance.
pub(crate) fn dedup_rows(rows: Vec<Row>) -> Result<Vec<Row>, ExecError> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for r in rows {
        let key = setop_row_key(&r);
        if seen.insert(key) {
            out.push(r);
        }
    }
    Ok(out)
}

/// v0.44: `INTERSECT ALL`: each distinct row appears
/// `min(left_count, right_count)` times. Uses HashMap for O(n).
pub(crate) fn intersect_all_rows(left: Vec<Row>, right: Vec<Row>) -> Result<Vec<Row>, ExecError> {
    let mut right_counts: std::collections::HashMap<Vec<u8>, usize> =
        std::collections::HashMap::new();
    for r in &right {
        *right_counts.entry(setop_row_key(r)).or_insert(0) += 1;
    }
    let mut out = Vec::new();
    for l in left {
        let key = setop_row_key(&l);
        if let Some(count) = right_counts.get_mut(&key) {
            if *count > 0 {
                *count -= 1;
                out.push(l);
            }
        }
    }
    Ok(out)
}

/// v0.44: `EXCEPT ALL`: each left row is emitted unless a matching right
/// row exists, consuming one right match per emitted suppression.
/// Uses HashMap for O(n).
pub(crate) fn except_all_rows(left: Vec<Row>, right: Vec<Row>) -> Result<Vec<Row>, ExecError> {
    let mut right_counts: std::collections::HashMap<Vec<u8>, usize> =
        std::collections::HashMap::new();
    for r in &right {
        *right_counts.entry(setop_row_key(r)).or_insert(0) += 1;
    }
    let mut out = Vec::new();
    for l in left {
        let key = setop_row_key(&l);
        if let Some(count) = right_counts.get_mut(&key) {
            if *count > 0 {
                *count -= 1;
                continue;
            }
        }
        out.push(l);
    }
    Ok(out)
}

/// v0.44: apply the set-operation root's `ORDER BY` / `OFFSET` / `LIMIT`
/// to the combined rows.
pub(crate) fn apply_setop_tail(
    outer: &[Scope],
    root: &SetOpRoot,
    mut acc: SelectOut,
) -> Result<SelectOut, ExecError> {
    if !root.order_by.is_empty() {
        // v0.46: validate the sort terms once up front, before touching any
        // rows. PG resolves set-operation ORDER BY at analysis time against
        // the leftmost branch's output names (see transformSetOperationStmt:
        // "make lists of the dummy vars and their names for use in parsing
        // ORDER BY"), so an invalid term must fail even when the combined
        // result is empty (e.g. `... EXCEPT ...` with no surviving rows).
        for term in &root.order_by {
            validate_setop_sort_term(term, &acc.columns)?;
        }
        // Build a scope over the combined output so ORDER BY expressions
        // can reference output columns by name.
        let schema: Vec<QCol> = acc
            .columns
            .iter()
            .map(|(n, ty)| QCol {
                qual: String::new(),
                name: n.clone(),
                ty: *ty,
                hidden: false,
                src_ord: 0,
            })
            .collect();
        let mut keyed: Vec<(Vec<Value>, Row)> = Vec::with_capacity(acc.rows.len());
        for row in acc.rows.drain(..) {
            let scope = Scope {
                schema: &schema,
                row: &row,
                prov: None,
            };
            let scopes = [scope];
            let mut keys = Vec::with_capacity(root.order_by.len());
            for term in &root.order_by {
                keys.push(eval_setop_sort_key(&scopes, outer, term, &acc.columns)?);
            }
            keyed.push((keys, row));
        }
        let mut sort_err: Option<ExecError> = None;
        keyed.sort_by(|(ka, _), (kb, _)| {
            if sort_err.is_some() {
                return std::cmp::Ordering::Equal;
            }
            for (i, term) in root.order_by.iter().enumerate() {
                match compare_values(&ka[i], &kb[i], term.desc, term.nulls_first) {
                    Ok(std::cmp::Ordering::Equal) => {}
                    Ok(ord) => return ord,
                    Err(e) => {
                        sort_err = Some(e);
                        return std::cmp::Ordering::Equal;
                    }
                }
            }
            std::cmp::Ordering::Equal
        });
        if let Some(e) = sort_err {
            return Err(e);
        }
        acc.rows = keyed.into_iter().map(|(_, r)| r).collect();
    }
    if let Some(off) = root.offset {
        let n = usize::try_from(off.max(0)).unwrap_or(usize::MAX);
        if n < acc.rows.len() {
            acc.rows.drain(..n);
        } else {
            acc.rows.clear();
        }
    }
    if let Some(lim) = root.limit {
        let n = usize::try_from(lim.max(0)).unwrap_or(usize::MAX);
        acc.rows.truncate(n);
    }
    Ok(acc)
}

/// v0.46: validate one set-operation ORDER BY term against the combined
/// output columns, without needing any row data. Split out of
/// `eval_setop_sort_key` so the terms are checked once up front in
/// `apply_setop_tail` — PG raises 42703/42803 at analysis time, i.e. even
/// when the result is empty.
pub(crate) fn validate_setop_sort_term(
    term: &OrderTerm,
    columns: &[(String, ColType)],
) -> Result<(), ExecError> {
    let ordinal: Option<usize> = match &term.expr {
        Expr::Literal(Literal::Int(n) | Literal::BigInt(n)) if *n >= 1 => usize::try_from(*n).ok(),
        _ => None,
    };
    if let Some(n) = ordinal {
        if n <= columns.len() {
            return Ok(());
        }
        return Err(exec_err(
            "42803",
            format!("ORDER BY position {n} is not in select list"),
        ));
    }
    // Bare column name: must match an output column.
    if let Expr::Column { name, .. } = &term.expr {
        if columns
            .iter()
            .any(|(col_name, _)| col_name.eq_ignore_ascii_case(name))
        {
            return Ok(());
        }
        return Err(exec_err(
            "42703",
            format!("column \"{name}\" does not exist"),
        ));
    }
    // Arbitrary expressions are not allowed in set-operation ORDER BY.
    Err(exec_err(
        "42703",
        "ORDER BY expressions must be output column names or ordinals".to_string(),
    ))
}

/// v0.44: evaluate one ORDER BY term of a set operation. PG restricts
/// set-operation ORDER BY to output-column ordinals (integer literals)
/// or bare output-column names. Anything else — including names that are
/// not output columns — is an error (SQLSTATE 42703).
pub(crate) fn eval_setop_sort_key(
    scopes: &[Scope],
    _outer: &[Scope],
    term: &OrderTerm,
    columns: &[(String, ColType)],
) -> Result<Value, ExecError> {
    // Terms were validated up front in `apply_setop_tail`; re-validate
    // here so this function's contract holds for every caller.
    validate_setop_sort_term(term, columns)?;
    if let Expr::Literal(Literal::Int(n) | Literal::BigInt(n)) = &term.expr {
        let i = usize::try_from(*n).unwrap_or(0);
        if i >= 1 && i <= columns.len() {
            return Ok(scopes[0].row[i - 1].clone());
        }
    }
    if let Expr::Column { name, .. } = &term.expr {
        for (i, (col_name, _)) in columns.iter().enumerate() {
            if col_name.eq_ignore_ascii_case(name) {
                return Ok(scopes[0].row[i].clone());
            }
        }
    }
    // Unreachable: the term validated above.
    Err(exec_err(
        "42703",
        "ORDER BY expressions must be output column names or ordinals".to_string(),
    ))
}

/// v0.11: qualifier -> real-table map for one query level (see
/// `Q::priv_scopes`). CTEs shadow real tables; views and derived
/// tables map to `None` (checked at their own query level).
pub(crate) fn priv_scope_for(q: &Q, stmt: &SelectStmt) -> Vec<(String, Option<String>)> {
    fn walk(q: &Q, item: &FromItem, out: &mut Vec<(String, Option<String>)>) {
        match item {
            FromItem::Table { name, alias, .. } => {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let is_cte = q.ctes.iter().rev().any(|b| b.name == *name);
                let real = if is_cte {
                    None
                } else {
                    q.eng
                        .db
                        .find_table(name, q.snap, &q.all_xids, q.session)
                        .map(|_| name.clone())
                };
                out.push((qual, real));
            }
            FromItem::Derived { alias, .. } | FromItem::Values { alias, .. } => {
                out.push((alias.clone(), None));
            }
            // v0.32: table function — no underlying table; privilege is
            // checked at the function's own level (none needed).
            FromItem::Function { name, alias, .. } => {
                out.push((alias.clone().unwrap_or_else(|| name.clone()), None))
            }
            FromItem::Join {
                left, right, alias, ..
            } => {
                walk(q, left, out);
                walk(q, right, out);
                // v0.23: `(a JOIN b ...) AS x` requalifies the output to
                // `x`; the using-alias (if any) is checked at its own
                // level like a derived table. Underlying tables remain
                // listed so unqualified refs keep their privilege checks.
                if let Some(x) = alias {
                    out.push((x.clone(), None));
                }
            }
        }
    }
    let mut out = Vec::new();
    for item in &stmt.from {
        walk(q, item, &mut out);
    }
    out
}

/// v0.11: column-level SELECT enforcement. Every column read at this
/// query level must be covered by table-level SELECT or a column-level
/// SELECT grant. Unresolvable references (unknown tables, view/CTE
/// columns) are skipped here: unknown relations fail later as 42P01,
/// and views/CTEs/derived tables are checked at their own level when
/// expanded. Correlated references resolve against outer levels via
/// `q.priv_scopes` (innermost last, current level included).
/// v1.96: require SELECT on every view named in this level's FROM
/// (PG19: permission denied for view). CTEs and real tables are
/// skipped; nested FROM items (joins) are walked.
pub(crate) fn check_view_privs(q: &Q, stmt: &SelectStmt) -> Result<(), ExecError> {
    fn walk(q: &Q, item: &crate::sql::FromItem, eff_role: &str) -> Result<(), ExecError> {
        match item {
            crate::sql::FromItem::Table { name, .. } => {
                if q.ctes.iter().any(|b| b.name == *name) {
                    return Ok(());
                }
                if q.eng
                    .db
                    .find_table(name, q.snap, &q.all_xids, q.session)
                    .is_some()
                {
                    return Ok(());
                }
                if let Some(v) = q.eng.db.find_view(name, q.snap, q.own) {
                    if v.owner != eff_role
                        && !crate::storage::is_superuser_snap(&q.eng.db, eff_role, q.snap, q.own)
                    {
                        let closure =
                            crate::storage::role_closure(&q.eng.db, eff_role, q.snap, q.own);
                        let ok = v.acl.iter().any(|e| {
                            (e.role == "public" || closure.iter().any(|n| n == &e.role))
                                && e.privs & crate::storage::PRIV_SELECT
                                    == crate::storage::PRIV_SELECT
                        });
                        if !ok {
                            return Err(exec_err(
                                "42501",
                                format!("permission denied for view \"{}\"", name),
                            ));
                        }
                    }
                }
                Ok(())
            }
            crate::sql::FromItem::Join { left, right, .. } => {
                walk(q, left, eff_role)?;
                walk(q, right, eff_role)
            }
            _ => Ok(()),
        }
    }
    let eff_role: &str = q.priv_role_override.as_deref().unwrap_or(q.role);
    for item in &stmt.from {
        walk(q, item, eff_role)?;
    }
    Ok(())
}

/// v2.63: PG expands RLS policies during parse analysis, so a table
/// referenced inside a policy's subquery is privilege-checked (as
/// the effective role) even under EXPLAIN, where no row ever
/// evaluates the qual (rowsecurity: EXPLAIN SELECT on a view whose
/// base policy subqueries z1_blacklist must 42501 for a role without
/// SELECT on it). Execution gets the same verdict from qual
/// evaluation; this pass gives the EXPLAIN validator parity. For
/// every RLS-enabled base table reachable from the FROM list
/// (through view definitions), require SELECT on each table/view
/// named inside its policies' subqueries.
pub(crate) fn check_policy_subquery_privs(
    q: &Q,
    stmt: &crate::sql::SelectStmt,
) -> Result<(), ExecError> {
    // Collect (base table, effective scan role) pairs: descending
    // into a view switches the effective role to the view owner
    // (definer rights) unless the view is security_invoker — the
    // same checkAsUser the executor's expansion installs, and the
    // role PG checks the view's underlying policies as.
    fn collect_from_tables(
        q: &Q,
        items: &[crate::sql::FromItem],
        role: &str,
        depth: usize,
        out: &mut Vec<(String, String)>,
    ) {
        if depth > 8 {
            return;
        }
        for item in items {
            match item {
                crate::sql::FromItem::Table { name, .. } => {
                    if q.eng
                        .db
                        .find_table(name, q.snap, &q.all_xids, q.session)
                        .is_some()
                    {
                        let pair = (name.clone(), role.to_string());
                        if !out.contains(&pair) {
                            out.push(pair);
                        }
                    } else if let Some(v) = q.eng.db.find_view(name, q.snap, q.own) {
                        if let Ok(crate::sql::Stmt::Select(sel)) =
                            crate::sql::parse_statement(&v.query)
                        {
                            let inner = if v.security_invoker {
                                role
                            } else {
                                v.owner.as_str()
                            };
                            collect_from_tables(q, &sel.from, inner, depth + 1, out);
                        }
                    }
                }
                crate::sql::FromItem::Join { left, right, .. } => {
                    collect_from_tables(q, std::slice::from_ref(left.as_ref()), role, depth, out);
                    collect_from_tables(q, std::slice::from_ref(right.as_ref()), role, depth, out);
                }
                crate::sql::FromItem::Derived { sub, .. } => {
                    collect_from_tables(q, &sub.from, role, depth + 1, out);
                }
                _ => {}
            }
        }
    }
    fn note_query_tables(qry: &crate::sql::SelectStmt, out: &mut Vec<String>) {
        for item in &qry.from {
            match item {
                crate::sql::FromItem::Table { name, .. } => {
                    if !out.contains(name) {
                        out.push(name.clone());
                    }
                }
                crate::sql::FromItem::Join { left, right, .. } => {
                    for side in [left, right] {
                        if let crate::sql::FromItem::Table { name, .. } = side.as_ref() {
                            if !out.contains(name) {
                                out.push(name.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(w) = &qry.where_ {
            collect_subquery_tables(w, out);
        }
        for it in &qry.items {
            if let crate::sql::SelectItem::Expr { expr, .. } = it {
                collect_subquery_tables(expr, out);
            }
        }
    }
    fn collect_subquery_tables(e: &crate::sql::Expr, out: &mut Vec<String>) {
        use crate::sql::Expr as E;
        match e {
            E::ScalarSub(qry) | E::ArraySubquery(qry) => note_query_tables(qry, out),
            E::Exists { sub, .. } => note_query_tables(sub, out),
            E::InSub { expr, sub, .. } => {
                collect_subquery_tables(expr, out);
                note_query_tables(sub, out);
            }
            E::Quantified { left, sub, .. } => {
                collect_subquery_tables(left, out);
                note_query_tables(sub, out);
            }
            E::Arith { left, right, .. }
            | E::Cmp { left, right, .. }
            | E::IsDistinctFrom { left, right, .. }
            | E::UserOp { left, right, .. } => {
                collect_subquery_tables(left, out);
                collect_subquery_tables(right, out);
            }
            E::And(a, b) | E::Or(a, b) | E::Concat(a, b) => {
                collect_subquery_tables(a, out);
                collect_subquery_tables(b, out);
            }
            E::Not(x)
            | E::Neg(x)
            | E::BitNot(x)
            | E::Cast { expr: x, .. }
            | E::Collate { expr: x, .. }
            | E::FieldAccess { expr: x, .. }
            | E::NamedArg { expr: x, .. }
            | E::IsNull { expr: x, .. }
            | E::IsBool { expr: x, .. } => collect_subquery_tables(x, out),
            E::AtTimeZone { expr, zone } => {
                collect_subquery_tables(expr, out);
                if let Some(z) = zone {
                    collect_subquery_tables(z, out);
                }
            }
            E::Func { args, .. } | E::Row(args) => {
                for a in args {
                    collect_subquery_tables(a, out);
                }
            }
            E::Agg { arg, arg2, .. } => {
                if let Some(a) = arg {
                    collect_subquery_tables(a, out);
                }
                if let Some(a) = arg2 {
                    collect_subquery_tables(a, out);
                }
            }
            E::Case {
                operand,
                whens,
                else_,
            } => {
                if let Some(o) = operand {
                    collect_subquery_tables(o, out);
                }
                for (w, t) in whens {
                    collect_subquery_tables(w, out);
                    collect_subquery_tables(t, out);
                }
                if let Some(el) = else_ {
                    collect_subquery_tables(el, out);
                }
            }
            E::Between {
                expr, low, high, ..
            } => {
                collect_subquery_tables(expr, out);
                collect_subquery_tables(low, out);
                collect_subquery_tables(high, out);
            }
            E::Like { expr, pattern, .. } | E::Regex { expr, pattern, .. } => {
                collect_subquery_tables(expr, out);
                collect_subquery_tables(pattern, out);
            }
            E::JsonOp { left, right, .. } => {
                collect_subquery_tables(left, out);
                collect_subquery_tables(right, out);
            }
            E::ArrayCtor { elems, .. } => {
                for a in elems {
                    collect_subquery_tables(a, out);
                }
            }
            E::Subscript { array, indices } => {
                collect_subquery_tables(array, out);
                for i in indices {
                    collect_subquery_tables(i, out);
                }
            }
            _ => {}
        }
    }
    let top_role: &str = q.priv_role_override.as_deref().unwrap_or(q.role);
    let mut bases: Vec<(String, String)> = Vec::new();
    collect_from_tables(q, &stmt.from, top_role, 0, &mut bases);
    for (base, eff_role) in &bases {
        let eff_role: &str = eff_role;
        if crate::storage::is_superuser_snap(&q.eng.db, eff_role, q.snap, q.own) {
            continue;
        }
        let closure = crate::storage::role_closure(&q.eng.db, eff_role, q.snap, q.own);
        let has_select = |owner: &str, acl: &[crate::storage::AclEntry]| -> bool {
            owner == eff_role
                || acl.iter().any(|e| {
                    (e.role == "public" || closure.iter().any(|n| n == &e.role))
                        && e.privs & crate::storage::PRIV_SELECT == crate::storage::PRIV_SELECT
                })
        };
        let Some(t) = q.eng.db.find_table(base, q.snap, &q.all_xids, q.session) else {
            continue;
        };
        if !t.rls_enabled || t.owner == eff_role {
            continue;
        }
        let mut refs: Vec<String> = Vec::new();
        for p in &t.policies {
            if let Some(u) = &p.using_expr {
                collect_subquery_tables(u, &mut refs);
            }
            if let Some(c) = &p.check_expr {
                collect_subquery_tables(c, &mut refs);
            }
        }
        for r in &refs {
            if let Some(rt) = q.eng.db.find_table(r, q.snap, &q.all_xids, q.session) {
                if !has_select(&rt.owner, &rt.acl) {
                    return Err(exec_err(
                        "42501",
                        format!(
                            "permission denied for table {}",
                            r.rsplit('.').next().unwrap_or(r)
                        ),
                    ));
                }
            } else if let Some(v) = q.eng.db.find_view(r, q.snap, q.own) {
                if !has_select(&v.owner, &v.acl) {
                    return Err(exec_err(
                        "42501",
                        format!(
                            "permission denied for view {}",
                            r.rsplit('.').next().unwrap_or(r)
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn check_select_col_privs(q: &Q, stmt: &SelectStmt) -> Result<(), ExecError> {
    use crate::sql::SelectItem;
    let mut refs: Vec<(Option<String>, String)> = Vec::new();
    let mut star = false;
    let mut star_quals: Vec<String> = Vec::new();
    for item in &stmt.items {
        match item {
            SelectItem::All => star = true,
            SelectItem::AllOf(qual) => star_quals.push(qual.clone()),
            SelectItem::CompositeStar(expr) => crate::sql::collect_col_refs(expr, &mut refs),
            SelectItem::Expr { expr, .. } => crate::sql::collect_col_refs(expr, &mut refs),
        }
    }
    if let Some(w) = &stmt.where_ {
        crate::sql::collect_col_refs(w, &mut refs);
    }
    for g in stmt.group_by.iter().flatten() {
        crate::sql::collect_col_refs(g, &mut refs);
    }
    if let Some(h) = &stmt.having {
        crate::sql::collect_col_refs(h, &mut refs);
    }
    for o in &stmt.order_by {
        crate::sql::collect_col_refs(&o.expr, &mut refs);
    }
    // v0.52: DISTINCT ON expressions read input columns too.
    for d in &stmt.distinct_on {
        crate::sql::collect_col_refs(d, &mut refs);
    }
    // v1.96: join conditions read columns too (PG19 selectedCols
    // covers ON expressions and USING columns; NATURAL joins merge
    // every common column). Derived/VALUES/function items belong to
    // their own scopes and are checked when they evaluate.
    fn collect_from_priv_refs(
        f: &crate::sql::FromItem,
        refs: &mut Vec<(Option<String>, String)>,
        natural: &mut bool,
    ) {
        if let crate::sql::FromItem::Join {
            left,
            right,
            on,
            using,
            natural: nat,
            ..
        } = f
        {
            if let Some(e) = on {
                crate::sql::collect_col_refs(e, refs);
            }
            for c in using {
                refs.push((None, c.clone()));
            }
            if *nat {
                *natural = true;
            }
            collect_from_priv_refs(left, refs, natural);
            collect_from_priv_refs(right, refs, natural);
        }
    }
    let mut has_natural = false;
    for f in &stmt.from {
        collect_from_priv_refs(f, &mut refs, &mut has_natural);
    }

    // All (table, column) pairs this level needs SELECT on.
    let mut needed: Vec<(String, String)> = Vec::new();
    let levels: Vec<&Vec<(String, Option<String>)>> = q.priv_scopes.iter().collect();
    // Does `table` currently have `col`?
    let has_col = |table: &str, col: &str| {
        // v1.96: system columns exist on every table for privilege
        // purposes (GRANT SELECT(tableoid) is legal in PG).
        if ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"].contains(&col) {
            return q
                .eng
                .db
                .find_table(table, q.snap, &q.all_xids, q.session)
                .is_some();
        }
        q.eng
            .db
            .find_table(table, q.snap, &q.all_xids, q.session)
            .map(|t| t.columns.iter().any(|(n, _)| n == col))
            .unwrap_or(false)
    };
    if star {
        if let Some(level) = levels.last() {
            for (_, real) in level.iter() {
                if let Some(t) = real {
                    if let Some(tab) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
                        for (cn, _) in &tab.columns {
                            needed.push((t.clone(), cn.clone()));
                        }
                    }
                }
            }
        }
    }
    // v1.96: qualifiers known to the scope stack (table aliases,
    // CTE/derived names). A qualifier that is NOT a scope entry is a
    // parenthesized-join alias (`(a JOIN b ...) j`): its columns are
    // the join sides' columns at this level, so its references fan
    // out over the innermost level like unqualified ones.
    let known_quals: std::collections::HashSet<&str> = levels
        .iter()
        .flat_map(|l| l.iter().map(|(qn, _)| qn.as_str()))
        .collect();
    // v1.96: join aliases ARE scope entries (with no real table), so
    // track them separately from the FROM tree: references through
    // them (`j.*`, `j.col`) fan out over the join's sides. Derived /
    // VALUES / function items make unqualified fan-out unsafe (their
    // output columns are not base-table columns).
    let mut join_aliases: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut has_derived_like = false;
    fn collect_from_shape(
        f: &crate::sql::FromItem,
        join_aliases: &mut std::collections::HashSet<String>,
        derived_like: &mut bool,
    ) {
        match f {
            crate::sql::FromItem::Join {
                left, right, alias, ..
            } => {
                if let Some(a) = alias {
                    join_aliases.insert(a.clone());
                }
                collect_from_shape(left, join_aliases, derived_like);
                collect_from_shape(right, join_aliases, derived_like);
            }
            crate::sql::FromItem::Derived { .. }
            | crate::sql::FromItem::Values { .. }
            | crate::sql::FromItem::Function { .. } => {
                *derived_like = true;
            }
            crate::sql::FromItem::Table { .. } => {}
        }
    }
    for f in &stmt.from {
        collect_from_shape(f, &mut join_aliases, &mut has_derived_like);
    }
    for sq in &star_quals {
        if let Some((t, _)) = resolve_priv_qual(&levels, Some(sq)) {
            if let Some(tab) = q.eng.db.find_table(&t, q.snap, &q.all_xids, q.session) {
                for (cn, _) in &tab.columns {
                    needed.push((t.clone(), cn.clone()));
                }
            }
        } else if !known_quals.contains(sq.as_str()) || join_aliases.contains(sq.as_str()) {
            if let Some(level) = levels.last() {
                for (_, real) in level.iter() {
                    if let Some(t) = real {
                        if let Some(tab) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
                            for (cn, _) in &tab.columns {
                                needed.push((t.clone(), cn.clone()));
                            }
                        }
                    }
                }
            }
        }
    }
    for (qual, col) in &refs {
        // Join-alias qualifiers fan out unqualified (see above).
        let eff_qual = match qual {
            Some(qn)
                if !known_quals.contains(qn.as_str()) || join_aliases.contains(qn.as_str()) =>
            {
                None
            }
            other => other.as_deref(),
        };
        let resolved = resolve_priv_ref(&levels, eff_qual, col, &has_col);
        if resolved.is_empty() && eff_qual.is_none() && col != "*" {
            // v1.96: a bare range name is a whole-row reference
            // (`SELECT atest5 FROM atest5`).
            if let Some(level) = levels.last() {
                if let Some((_, real)) = level.iter().find(|(qn, _)| qn == col) {
                    if let Some(t) = real {
                        if let Some(tab) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
                            for (cn, _) in &tab.columns {
                                needed.push((t.clone(), cn.clone()));
                            }
                        }
                    }
                    continue;
                }
                // v1.96: a reference that resolves nowhere at a
                // join level is a join output column renamed by
                // positional column aliases (`b(one,x,y,z)`): its
                // privilege identity is one of the sides' columns.
                // Without a positional map we conservatively require
                // every column of the level's base tables (the suite
                // cases — renamed columns the role cannot read —
                // then fail exactly like PG).
                let real_tables: Vec<&String> =
                    level.iter().filter_map(|(_, r)| r.as_ref()).collect();
                if real_tables.len() > 1 && !has_derived_like {
                    for t in real_tables {
                        if let Some(tab) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
                            for (cn, _) in &tab.columns {
                                needed.push((t.clone(), cn.clone()));
                            }
                        }
                    }
                    continue;
                }
            }
        }
        if col == "*" && resolved.is_empty() && eff_qual.is_none() {
            // v1.96: a whole-row reference through a join alias
            // (`(j.*) IS NULL`) needs every column of every side.
            if let Some(level) = levels.last() {
                for (_, real) in level.iter() {
                    if let Some(t) = real {
                        if let Some(tab) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
                            for (cn, _) in &tab.columns {
                                needed.push((t.clone(), cn.clone()));
                            }
                        }
                    }
                }
            }
        }
        for (t, _) in resolved {
            if col == "*" {
                // v1.96: a whole-row reference needs SELECT on every
                // column of the range (PG19 aclchk.c whole-row rule:
                // table-level SELECT or all columns covered).
                if let Some(tab) = q.eng.db.find_table(&t, q.snap, &q.all_xids, q.session) {
                    for (cn, _) in &tab.columns {
                        needed.push((t.clone(), cn.clone()));
                    }
                }
            } else {
                needed.push((t, col.clone()));
            }
        }
    }
    // v1.96: NATURAL JOIN merges every common column of the two
    // sides; approximate over the innermost level's base tables:
    // any column name present in two or more of them is merged.
    if has_natural {
        if let Some(level) = levels.last() {
            let mut counts: std::collections::HashMap<&str, Vec<&str>> =
                std::collections::HashMap::new();
            for (_, real) in level.iter() {
                if let Some(t) = real {
                    if let Some(tab) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
                        for (cn, _) in &tab.columns {
                            counts.entry(cn.as_str()).or_default().push(t.as_str());
                        }
                    }
                }
            }
            for (cn, ts) in &counts {
                if ts.len() > 1 {
                    for t in ts {
                        needed.push((t.to_string(), cn.to_string()));
                    }
                }
            }
        }
    }
    let eff_role: &str = q.priv_role_override.as_deref().unwrap_or(q.role);
    let closure = crate::storage::role_closure(&q.eng.db, eff_role, q.snap, q.own);
    // v1.96: PG19's empty-selectedCols rule (ExecCheckOneRelPerms):
    // a query referencing no columns at all (`SELECT 1 FROM t`)
    // still needs SELECT on the table or on ANY of its columns, for
    // every base table at this level.
    if needed.is_empty() && !star && star_quals.is_empty() {
        if let Some(level) = levels.last() {
            for (_, real) in level.iter() {
                if let Some(t) = real {
                    if let Some(tab) = q.eng.db.find_table(t, q.snap, &q.all_xids, q.session) {
                        let table_bits = crate::storage::table_privs_in(
                            &q.eng.db, eff_role, tab, &closure, q.snap, q.own,
                        );
                        let any_col = tab.columns.iter().any(|(cn, _)| {
                            crate::storage::column_privs_in(
                                &q.eng.db, eff_role, tab, cn, &closure, q.snap, q.own,
                            ) & crate::storage::PRIV_SELECT
                                == crate::storage::PRIV_SELECT
                        });
                        if table_bits & crate::storage::PRIV_SELECT != crate::storage::PRIV_SELECT
                            && !any_col
                        {
                            return Err(exec_err(
                                "42501",
                                format!("permission denied for table \"{}\"", t),
                            ));
                        }
                    }
                }
            }
        }
    }
    for (t, c) in &needed {
        let tab = q
            .eng
            .db
            .find_table(t, q.snap, &q.all_xids, q.session)
            .expect("resolved from a live table above");
        let have =
            crate::storage::column_privs_in(&q.eng.db, eff_role, tab, c, &closure, q.snap, q.own);
        if have & crate::storage::PRIV_SELECT != crate::storage::PRIV_SELECT {
            return Err(exec_err(
                "42501",
                format!("permission denied for column \"{}\" of table \"{}\"", c, t),
            ));
        }
    }
    Ok(())
}

/// Resolve a qualified name to its table: the innermost level
/// containing the qualifier wins. Returns `None` when the qualifier
/// names a view/CTE/derived table (checked at its own level) or is
/// unknown (fails later as 42P01).
pub(crate) fn resolve_priv_qual(
    levels: &[&Vec<(String, Option<String>)>],
    qual: Option<&str>,
) -> Option<(String, ())> {
    let qual = qual?;
    for level in levels.iter().rev() {
        if let Some((_, real)) = level.iter().find(|(qn, _)| qn == qual) {
            return real.clone().map(|t| (t, ()));
        }
    }
    None
}

/// Resolve a column reference to the (table, column) pairs it may read,
/// mirroring the executor's innermost-first scope resolution:
/// a qualified ref binds to the innermost level holding the qualifier;
/// an unqualified ref binds to the innermost level with a table
/// carrying that column (all such tables, if several — the query is
/// ambiguous and fails anyway).
pub(crate) fn resolve_priv_ref(
    levels: &[&Vec<(String, Option<String>)>],
    qual: Option<&str>,
    col: &str,
    has_col: &dyn Fn(&str, &str) -> bool,
) -> Vec<(String, ())> {
    if qual.is_some() {
        return resolve_priv_qual(levels, qual).into_iter().collect();
    }
    for level in levels.iter().rev() {
        let mut found = Vec::new();
        for (_, real) in level.iter() {
            if let Some(t) = real {
                if has_col(t, col) {
                    found.push((t.clone(), ()));
                }
            }
        }
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------
// v1.96: pg_largeobject / pg_largeobject_metadata (virtual).
// ---------------------------------------------------------------------

pub(crate) fn pg_largeobject_scan(db: &Database, kind: &str) -> (Vec<QCol>, Vec<QRow>) {
    if kind == "pg_largeobject_metadata" {
        let schema = vec![
            qcol("pg_largeobject_metadata", "oid", ColType::Int),
            qcol("pg_largeobject_metadata", "lomowner", ColType::Int),
            // aclitem[] has no ColType; rendered as text[] values.
            qcol("pg_largeobject_metadata", "lomacl", ColType::Text),
        ];
        let mut oids: Vec<i64> = db.large_objects.keys().cloned().collect();
        oids.sort();
        let mut rows = Vec::new();
        for oid in oids {
            let owner = db
                .lo_owners
                .get(&oid)
                .cloned()
                .unwrap_or_else(|| "postgres".to_string());
            let acl_val = match db.lo_acls.get(&oid) {
                None => Value::Null,
                Some(entries) => {
                    // v1.96: PG's lomacl leads with the owner item
                    // once any grant exists; LO letters are r/w with
                    // per-letter grant-option stars.
                    let lo_item = |e: &crate::storage::AclEntry| -> String {
                        let who = if e.role == "public" {
                            String::new()
                        } else {
                            e.role.clone()
                        };
                        let grantor = if e.grantor.is_empty() {
                            owner.clone()
                        } else {
                            e.grantor.clone()
                        };
                        let mut s = format!("{}=", who);
                        if e.privs & crate::storage::PRIV_SELECT != 0 {
                            s.push('r');
                            if e.grant_option & crate::storage::PRIV_SELECT != 0 {
                                s.push('*');
                            }
                        }
                        if e.privs & crate::storage::PRIV_UPDATE != 0 {
                            s.push('w');
                            if e.grant_option & crate::storage::PRIV_UPDATE != 0 {
                                s.push('*');
                            }
                        }
                        s.push('/');
                        s.push_str(&grantor);
                        s
                    };
                    let mut items: Vec<Value> = Vec::new();
                    if !entries.iter().any(|e| e.role == owner) {
                        items.push(Value::text(lo_item(&crate::storage::AclEntry {
                            role: owner.clone(),
                            privs: crate::storage::PRIV_SELECT | crate::storage::PRIV_UPDATE,
                            grant_option: 0,
                            grantor: String::new(),
                        })));
                    }
                    items.extend(entries.iter().map(|e| Value::text(lo_item(e))));
                    Value::Array(Box::new(crate::storage::ArrayVal {
                        elem: crate::storage::ArrayElem::Text,
                        dims: vec![items.len() as i32],
                        lower: vec![1],
                        elems: items,
                    }))
                }
            };
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int(oid),
                    Value::Int(role_oid_pub(&owner) as i64),
                    acl_val,
                ]),
                prov: Vec::new(),
            });
        }
        return (schema, rows);
    }
    // pg_largeobject: pages of 2048 bytes (LOBLKSIZE).
    let schema = vec![
        qcol("pg_largeobject", "loid", ColType::Int),
        qcol("pg_largeobject", "pageno", ColType::Int),
        qcol("pg_largeobject", "data", ColType::Bytea),
    ];
    let mut oids: Vec<i64> = db.large_objects.keys().cloned().collect();
    oids.sort();
    let mut rows = Vec::new();
    for oid in oids {
        let data = &db.large_objects[&oid];
        if data.is_empty() {
            continue;
        }
        for (i, chunk) in data.chunks(2048).enumerate() {
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int(oid),
                    Value::Int(i as i64),
                    Value::Bytea(chunk.to_vec()),
                ]),
                prov: Vec::new(),
            });
        }
    }
    (schema, rows)
}

/// Role OID (name_oid hash; postgres = 10) — catalog-local wrapper.
pub(crate) fn role_oid_pub(name: &str) -> u32 {
    crate::exec::role_oid(name)
}

/// Deterministic OID for a default-ACL rule row (pg_default_acl.oid).
pub(crate) fn default_acl_oid(d: &crate::storage::DefaultAcl) -> i64 {
    let key = format!("{}|{}|{}|{}", d.creator, d.kind, d.grantee, d.schema);
    name_oid(&key) as i64
}

/// OID of a schema (pg_namespace.oid): PG's fixed oids for pg_catalog
/// (11) and public (2200); name_oid otherwise.
pub(crate) fn schema_oid(name: &str) -> i64 {
    match name {
        "pg_catalog" => 11,
        "public" => 2200,
        other => name_oid(other) as i64,
    }
}

pub(crate) fn pg_namespace_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = vec![
        qcol("pg_namespace", "oid", ColType::Int),
        qcol("pg_namespace", "nspname", ColType::Text),
        qcol("pg_namespace", "nspowner", ColType::Int),
        qcol("pg_namespace", "nspacl", ColType::Text),
    ];
    let mut rows = Vec::new();
    for s in &db.schemas {
        let owner = db
            .schema_owners
            .get(s)
            .cloned()
            .unwrap_or_else(|| "postgres".to_string());
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(schema_oid(s)),
                Value::text(s.as_str()),
                Value::Int(role_oid_pub(&owner) as i64),
                Value::Null,
            ]),
            prov: Vec::new(),
        });
    }
    // v2.65: the session temp namespace row (PG names it pg_temp_N
    // with a per-backend oid; this engine's stand-in is the fixed
    // "pg_temp" with schema_oid("pg_temp"), matching the temp
    // tables' pg_class relnamespace). create_view's
    // `nspname LIKE 'pg_temp%'` scans need the row to exist.
    if !db.schemas.iter().any(|s| s == "pg_temp") {
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(schema_oid("pg_temp")),
                Value::text("pg_temp"),
                Value::Int(role_oid_pub("postgres") as i64),
                Value::Null,
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

pub(crate) fn pg_default_acl_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = vec![
        qcol("pg_default_acl", "oid", ColType::Int),
        qcol("pg_default_acl", "defaclrole", ColType::Int),
        qcol("pg_default_acl", "defaclnamespace", ColType::Int),
        qcol("pg_default_acl", "defaclobjtype", ColType::SingleChar),
        qcol("pg_default_acl", "defaclacl", ColType::Text),
    ];
    let mut rows = Vec::new();
    for d in &db.default_acls {
        let grantor = d.creator.clone();
        let item = crate::exec::aclitem_text_for(
            &crate::storage::AclEntry {
                role: d.grantee.clone(),
                privs: d.privs,
                grant_option: 0,
                grantor: String::new(),
            },
            &grantor,
        );
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(default_acl_oid(d)),
                Value::Int(role_oid_pub(&d.creator) as i64),
                Value::Int(if d.schema.is_empty() {
                    0
                } else {
                    schema_oid(&d.schema)
                }),
                Value::SingleChar(d.kind as u8),
                Value::Array(Box::new(crate::storage::ArrayVal {
                    elem: crate::storage::ArrayElem::Text,
                    dims: vec![1],
                    lower: vec![1],
                    elems: vec![Value::text(item)],
                })),
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

/// pg_shdepend: owner ('o') rows for tables/views/sequences/functions
/// and acl ('a') rows for default-ACL rules (the shapes the parity
/// suites query).
pub(crate) fn pg_shdepend_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = vec![
        qcol("pg_shdepend", "dbid", ColType::Int),
        qcol("pg_shdepend", "classid", ColType::Int),
        qcol("pg_shdepend", "objid", ColType::Int),
        qcol("pg_shdepend", "objsubid", ColType::Int),
        qcol("pg_shdepend", "refclassid", ColType::Int),
        qcol("pg_shdepend", "refobjid", ColType::Int),
        qcol("pg_shdepend", "deptype", ColType::SingleChar),
    ];
    let mut rows = Vec::new();
    let mut push = |classid: i64, objid: i64, refobjid: i64, deptype: u8| {
        rows.push(QRow {
            cells: Row::new(vec![
                // v1.96: dbid is the containing database's OID (5,
                // matching pg_database_scan) for database-local
                // objects — PG uses 0 only for shared objects.
                Value::Int(5),
                Value::Int(classid),
                Value::Int(objid),
                Value::Int(0),
                Value::Int(1260),
                Value::Int(refobjid),
                Value::SingleChar(deptype),
            ]),
            prov: Vec::new(),
        });
    };
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    for n in names {
        if let Some(t) = db.find_table(n, snap, &[own], session) {
            push(1259, t.oid as i64, role_oid_pub(&t.owner) as i64, b'o');
        }
    }
    for d in &db.default_acls {
        push(
            // pg_default_acl's class OID is 826 (2328 was
            // pg_foreign_data_wrapper — the deptype-'a' counts in
            // privileges.sql compare classid to 'pg_default_acl').
            826,
            default_acl_oid(d),
            role_oid_pub(&d.grantee) as i64,
            b'a',
        );
    }
    // v2.36: FDW / server owner rows are SHARED dependencies
    // (dbid = 0 in PG).
    for f in &db.fdws {
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(0),
                Value::Int(2328),
                Value::Int(f.oid as i64),
                Value::Int(0),
                Value::Int(1260),
                Value::Int(role_oid_pub(&f.owner) as i64),
                Value::SingleChar(b'o'),
            ]),
            prov: Vec::new(),
        });
    }
    for s in &db.foreign_servers {
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(0),
                Value::Int(1417),
                Value::Int(s.oid as i64),
                Value::Int(0),
                Value::Int(1260),
                Value::Int(role_oid_pub(&s.owner) as i64),
                Value::SingleChar(b'o'),
            ]),
            prov: Vec::new(),
        });
    }
    // v2.47: policy -> role shared dependencies ('r').
    rows.extend(pg_shdepend_policy_rows(db, snap, own, session));
    (schema, rows)
}

/// v2.59: pg_aggregate (PG19 pg_aggregate.dat column order). Rows are
/// the USER aggregates from the registry (builtins are served by the
/// AggFunc machinery and are not materialized here — the suites that
/// read pg_aggregate filter to user aggregates by aggfnoid).
/// regproc columns ride as display text (this engine's regproc
/// representation); a missing function renders `-` (OID 0 in PG).
pub(crate) fn pg_aggregate_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("aggfnoid", ColType::Regproc),
        ("aggkind", ColType::SingleChar),
        ("aggnumdirectargs", ColType::SmallInt),
        ("aggtransfn", ColType::Regproc),
        ("aggfinalfn", ColType::Regproc),
        ("aggcombinefn", ColType::Regproc),
        ("aggserialfn", ColType::Regproc),
        ("aggdeserialfn", ColType::Regproc),
        ("aggmtransfn", ColType::Regproc),
        ("aggminvtransfn", ColType::Regproc),
        ("aggfinalextra", ColType::Bool),
        ("aggmfinalextra", ColType::Bool),
        ("aggfinalmodify", ColType::SingleChar),
        ("aggmfinalmodify", ColType::SingleChar),
        ("aggsortop", ColType::Int),
        ("aggtranstype", ColType::Oid),
        ("aggtransspace", ColType::Int),
        ("aggmtranstype", ColType::Oid),
        ("aggmtransspace", ColType::Int),
        ("agginitval", ColType::Text),
        ("aggminitval", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_aggregate", n, ty))
    .collect()
}

pub(crate) fn pg_aggregate_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_aggregate_schema();
    let mut keys: Vec<&String> = db.aggregates.keys().collect();
    keys.sort();
    let mut rows = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        let a = &db.aggregates[*key];
        let bare = key
            .split('\u{1}')
            .next()
            .unwrap_or(key)
            .rsplit('.')
            .next()
            .unwrap_or(key)
            .to_string();
        let rp = |o: &Option<String>| -> Value {
            match o {
                Some(s) => Value::text(s.rsplit('.').next().unwrap_or(s).to_string()),
                None => Value::text("-"),
            }
        };
        let kind = if a.hypothetical {
            b'h'
        } else if a.ordered_set {
            b'o'
        } else {
            b'n'
        };
        let ndirect = a.arg_types.iter().filter(|t| t.as_str() != "*").count() as i64;
        let transtype = if a.stype.eq_ignore_ascii_case("internal") {
            2281 // PG19 pg_type oid for the internal pseudo-type.
        } else {
            crate::exec::type_oid_for_name(db, &a.stype)
                .map(|o| o as i64)
                .unwrap_or(0)
        };
        let cells = vec![
            Value::Int(50000 + i as i64),
            Value::text(bare),
            Value::SingleChar(kind),
            Value::SmallInt(ndirect as i16),
            Value::text(a.sfunc.rsplit('.').next().unwrap_or(&a.sfunc).to_string()),
            rp(&a.finalfunc),
            rp(&a.combinefunc),
            rp(&a.serialfunc),
            rp(&a.deserialfunc),
            Value::text("-"),
            Value::text("-"),
            Value::Bool(false),
            Value::Bool(false),
            Value::SingleChar(a.finalfunc_modify),
            Value::SingleChar(b'r'),
            Value::Int(0),
            Value::Int(transtype),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            a.initcond
                .as_ref()
                .map(|s| Value::text(s.clone()))
                .unwrap_or(Value::Null),
            Value::Null,
        ];
        rows.push(QRow {
            cells: Row::new(cells),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

/// Empty virtual catalogs whose mere existence the suites probe
/// (COUNT(*) >= 0 shape).
/// v2.60: pg_ts_dict / pg_ts_config / pg_ts_config_map /
/// pg_ts_parser / pg_ts_template scans (PG19 catalog layouts).
/// regproc columns ride as this engine's regproc stand-in OIDs
/// (tsdict::regproc_oid — nonzero, stable); namespace is pg_catalog
/// (11); owners resolve through role_oid_pub.
pub(crate) fn pg_ts_scan(db: &Database, name: &str) -> (Vec<QCol>, Vec<QRow>) {
    use crate::exec::tsdict as tsd;
    let q = |n: &str, ty: ColType| qcol(name, n, ty);
    match name {
        "pg_ts_dict" => {
            let schema = vec![
                q("oid", ColType::Int),
                q("dictname", ColType::Text),
                q("dictnamespace", ColType::Int),
                q("dictowner", ColType::Int),
                q("dicttemplate", ColType::Int),
                q("dictinitoption", ColType::Text),
            ];
            let mut rows = Vec::new();
            for d in tsd::all_dicts(db) {
                let tmpl_oid = tsd::find_template(db, &d.template)
                    .map(|t| t.oid as i64)
                    .unwrap_or(0);
                let opts: Vec<(String, String, bool)> = d.options.clone();
                rows.push(QRow {
                    cells: Row::new(vec![
                        Value::Int(d.oid as i64),
                        Value::text(d.name.clone()),
                        Value::Int(11),
                        Value::Int(role_oid_pub(&d.owner) as i64),
                        Value::Int(tmpl_oid),
                        match tsd::dict_init_option_text(&opts) {
                            Some(t) => Value::text(t),
                            None => Value::Null,
                        },
                    ]),
                    prov: Vec::new(),
                });
            }
            (schema, rows)
        }
        "pg_ts_config" => {
            let schema = vec![
                q("oid", ColType::Int),
                q("cfgname", ColType::Text),
                q("cfgnamespace", ColType::Int),
                q("cfgowner", ColType::Int),
                q("cfgparser", ColType::Int),
            ];
            let mut rows = Vec::new();
            for c in tsd::all_configs(db) {
                let p_oid = tsd::find_parser(db, &c.parser)
                    .map(|p| p.oid as i64)
                    .unwrap_or(0);
                rows.push(QRow {
                    cells: Row::new(vec![
                        Value::Int(c.oid as i64),
                        Value::text(c.name.clone()),
                        Value::Int(11),
                        Value::Int(role_oid_pub(&c.owner) as i64),
                        Value::Int(p_oid),
                    ]),
                    prov: Vec::new(),
                });
            }
            (schema, rows)
        }
        "pg_ts_config_map" => {
            let schema = vec![
                q("mapcfg", ColType::Int),
                q("maptokentype", ColType::Int),
                q("mapseqno", ColType::Int),
                q("mapdict", ColType::Int),
            ];
            let mut rows = Vec::new();
            for c in tsd::all_configs(db) {
                // PG orders map rows by (cfg, tokentype, seqno) in
                // the catalog's physical order; emit grouped by
                // token type with seqno = position in the chain.
                let mut by_tok: std::collections::BTreeMap<i32, Vec<&crate::storage::TsMapEntry>> =
                    std::collections::BTreeMap::new();
                for m in &c.mappings {
                    by_tok.entry(m.tokid).or_default().push(m);
                }
                for (tokid, entries) in by_tok {
                    for (i, m) in entries.iter().enumerate() {
                        let d_oid = tsd::find_dict(db, &m.dict)
                            .map(|d| d.oid as i64)
                            .unwrap_or(0);
                        rows.push(QRow {
                            cells: Row::new(vec![
                                Value::Int(c.oid as i64),
                                Value::Int(tokid as i64),
                                Value::Int((i + 1) as i64),
                                Value::Int(d_oid),
                            ]),
                            prov: Vec::new(),
                        });
                    }
                }
            }
            (schema, rows)
        }
        "pg_ts_parser" => {
            let schema = vec![
                q("oid", ColType::Int),
                q("prsname", ColType::Text),
                q("prsnamespace", ColType::Int),
                q("prsstart", ColType::Int),
                q("prstoken", ColType::Int),
                q("prsend", ColType::Int),
                q("prsheadline", ColType::Int),
                q("prslextype", ColType::Int),
            ];
            let mut rows = Vec::new();
            for p in tsd::all_parsers(db) {
                rows.push(QRow {
                    cells: Row::new(vec![
                        Value::Int(p.oid as i64),
                        Value::text(p.name.clone()),
                        Value::Int(11),
                        Value::Int(tsd::regproc_oid(&p.start)),
                        Value::Int(tsd::regproc_oid(&p.gettoken)),
                        Value::Int(tsd::regproc_oid(&p.end)),
                        Value::Int(p.headline.as_deref().map(tsd::regproc_oid).unwrap_or(0)),
                        Value::Int(tsd::regproc_oid(&p.lextypes)),
                    ]),
                    prov: Vec::new(),
                });
            }
            (schema, rows)
        }
        _ => {
            // pg_ts_template
            let schema = vec![
                q("oid", ColType::Int),
                q("tmplname", ColType::Text),
                q("tmplnamespace", ColType::Int),
                q("tmplinit", ColType::Int),
                q("tmpllexize", ColType::Int),
            ];
            let mut rows = Vec::new();
            for t in tsd::all_templates(db) {
                rows.push(QRow {
                    cells: Row::new(vec![
                        Value::Int(t.oid as i64),
                        Value::text(t.name.clone()),
                        Value::Int(11),
                        Value::Int(t.init.as_deref().map(tsd::regproc_oid).unwrap_or(0)),
                        Value::Int(tsd::regproc_oid(&t.lexize)),
                    ]),
                    prov: Vec::new(),
                });
            }
            (schema, rows)
        }
    }
}

pub(crate) fn pg_empty_stub_scan(name: &str) -> (Vec<QCol>, Vec<QRow>) {
    let schema = vec![qcol(name, "oid", ColType::Int)];
    (schema, Vec::new())
}

/// v1.96: pg_stat_activity (PG19 system_views.sql column order).
/// Rows: the standard background backends (usesysid NULL — they are
/// bootstrap-owned, which is why pg_signal_backend-owned functions
/// cannot terminate them) plus one client-backend row for the
/// calling session. Timestamps and wait events are NULL/empty; no
/// suite compares them cell-by-cell.
pub(crate) fn pg_stat_activity_schema() -> Vec<QCol> {
    [
        ("datid", ColType::Int),
        ("datname", ColType::Text),
        ("pid", ColType::Int),
        ("leader_pid", ColType::Int),
        ("usesysid", ColType::Int),
        ("usename", ColType::Text),
        ("application_name", ColType::Text),
        ("client_addr", ColType::Text),
        ("client_hostname", ColType::Text),
        ("client_port", ColType::Int),
        ("backend_start", ColType::Timestamptz),
        ("xact_start", ColType::Timestamptz),
        ("query_start", ColType::Timestamptz),
        ("state_change", ColType::Timestamptz),
        ("wait_event_type", ColType::Text),
        ("wait_event", ColType::Text),
        ("state", ColType::Text),
        ("backend_xid", ColType::Int),
        ("backend_xmin", ColType::Int),
        ("query_id", ColType::BigInt),
        ("query", ColType::Text),
        ("backend_type", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_stat_activity", n, ty))
    .collect()
}

/// v2.21: pg_collation (PG19 column order). The predefined rows
/// are the builtin/default/libc anchors plus a small ICU set —
/// this engine does not import the OS/ICU catalogs (thousands of
/// rows in PG); CREATE COLLATION registry rows are appended.
pub(crate) fn pg_collation_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("collname", ColType::Name),
        ("collnamespace", ColType::Int),
        ("collowner", ColType::Int),
        ("collprovider", ColType::SingleChar),
        ("collisdeterministic", ColType::Bool),
        ("collencoding", ColType::Int),
        ("collcollate", ColType::Text),
        ("collctype", ColType::Text),
        ("colllocale", ColType::Text),
        ("colliculocale", ColType::Text),
        ("collicurules", ColType::Text),
        ("collversion", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_collation", n, ty))
    .collect()
}

pub(crate) fn pg_collation_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_collation_schema();
    let owner_oid = role_oid_pub(&db.db_owner) as i64;
    // (oid, name, provider, deterministic, collcollate, colllocale)
    let mut rows: Vec<(i64, &str, u8, bool, Option<&str>, Option<&str>)> = vec![
        (100, "default", b'd', true, None, None),
        (950, "C", b'b', true, Some("C"), None),
        (961, "POSIX", b'b', true, Some("POSIX"), None),
        (810, "ucs_basic", b'b', true, None, Some("C")),
        (811, "unicode", b'i', true, None, Some("und")),
        (812, "pg_c_utf8", b'b', true, None, Some("C.UTF-8")),
        (
            813,
            "pg_unicode_fast",
            b'b',
            true,
            None,
            Some("PG_UNICODE_FAST"),
        ),
        (814, "en-x-icu", b'i', true, None, Some("en")),
        (815, "de-x-icu", b'i', true, None, Some("de")),
        (816, "und-x-icu", b'i', true, None, Some("und")),
    ];
    let mut extra: Vec<(i64, String, u8, bool, Option<String>, Option<String>)> = Vec::new();
    for (i, (name, def)) in db.collations.iter().enumerate() {
        let (ccollate, clocale) = match def.provider {
            'i' => (None, def.locale.clone()),
            _ => (def.locale.clone(), None),
        };
        extra.push((
            20000 + i as i64,
            name.clone(),
            def.provider as u8,
            def.deterministic,
            ccollate,
            clocale,
        ));
    }
    let mut out: Vec<QRow> = Vec::new();
    let mut push = |oid: i64,
                    name: &str,
                    prov: u8,
                    det: bool,
                    ccollate: Option<&str>,
                    clocale: Option<&str>| {
        out.push(QRow {
            cells: Row::new(vec![
                Value::Int(oid),
                Value::text(name),
                Value::Int(11),
                Value::Int(owner_oid),
                Value::SingleChar(prov),
                Value::Bool(det),
                Value::Int(-1),
                ccollate.map(Value::text).unwrap_or(Value::Null),
                ccollate.map(Value::text).unwrap_or(Value::Null),
                clocale.map(Value::text).unwrap_or(Value::Null),
                Value::Null,
                Value::Null,
                Value::Null,
            ]),
            prov: Vec::new(),
        });
    };
    for (oid, n, p, d, cc, cl) in rows.drain(..) {
        push(oid, n, p, d, cc, cl);
    }
    for (oid, n, p, d, cc, cl) in &extra {
        push(*oid, n, *p, *d, cc.as_deref(), cl.as_deref());
    }
    (schema, out)
}

/// v2.50: pg_enum (PG19 column order), synthesized from the type
/// registry's enum definitions. Row OIDs are the catalog name hash
/// of `type:label` (this engine does not allocate real pg_enum OIDs;
/// nothing in the corpus compares them).
pub(crate) fn pg_enum_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("enumtypid", ColType::Int),
        ("enumsortorder", ColType::Float4),
        ("enumlabel", ColType::Name),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_enum", n, ty))
    .collect()
}

pub(crate) fn pg_enum_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_enum_schema();
    let mut names: Vec<&String> = db.types.keys().collect();
    names.sort();
    let mut out: Vec<QRow> = Vec::new();
    for name in names {
        let Some(labels) = db.types[name].enum_labels.as_ref() else {
            continue;
        };
        let typid = name_oid(name) as i64;
        for (label, order) in labels {
            out.push(QRow {
                cells: Row::new(vec![
                    Value::Int(name_oid(&format!("{}:{}", name, label)) as i64),
                    Value::Int(typid),
                    Value::Float4(*order),
                    Value::text(label.clone()),
                ]),
                prov: Vec::new(),
            });
        }
    }
    (schema, out)
}

/// v2.50: pg_type (PG19 column order), synthesized from the type
/// registry: one row per user-defined type (shell / composite /
/// domain / range / enum). Builtin types are not synthesized — this
/// engine's other catalogs hardcode the builtin rows they need, and
/// the corpus's pg_type uses against builtins were already failing
/// (42P01) before this catalog existed. typtype follows PG19:
/// 'b' base/shell, 'c' composite, 'd' domain, 'e' enum, 'r' range.
pub(crate) fn pg_type_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("typname", ColType::Name),
        ("typnamespace", ColType::Int),
        ("typowner", ColType::Int),
        ("typlen", ColType::SmallInt),
        ("typbyval", ColType::Bool),
        ("typtype", ColType::SingleChar),
        ("typcategory", ColType::SingleChar),
        ("typispreferred", ColType::Bool),
        ("typisdefined", ColType::Bool),
        ("typdelim", ColType::SingleChar),
        ("typrelid", ColType::Int),
        ("typelem", ColType::Int),
        ("typarray", ColType::Int),
        ("typinput", ColType::Int),
        ("typoutput", ColType::Int),
        ("typreceive", ColType::Int),
        ("typsend", ColType::Int),
        ("typmodin", ColType::Int),
        ("typmodout", ColType::Int),
        ("typanalyze", ColType::Int),
        ("typalign", ColType::SingleChar),
        ("typstorage", ColType::SingleChar),
        ("typnotnull", ColType::Bool),
        ("typbasetype", ColType::Int),
        ("typtypmod", ColType::Int),
        ("typndims", ColType::Int),
        ("typcollation", ColType::Int),
        ("typdefaultbin", ColType::Text),
        ("typdefault", ColType::Text),
        ("typacl", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_type", n, ty))
    .collect()
}

/// v2.54: PG19 makeArrayTypeName — the array type of `base` is
/// `_<base>`, with extra leading underscores prepended until the
/// name is free among type and relation names (after
/// `ALTER TABLE attmp_array2 RENAME TO _attmp_array`, attmp_array's
/// array type is `__attmp_array`, exactly as PG reports it).
pub(crate) fn array_type_name(db: &Database, base: &str) -> String {
    let taken = array_type_name_taken_set(db);
    array_type_name_with(&taken, base)
}

/// The set of type and relation names `array_type_name` collides
/// against. Building this once and reusing it across every
/// `array_type_name_with` call in a single `pg_type_scan` avoids
/// rebuilding an O(T+N)-sized `HashSet` on each of the T+N calls a
/// full scan makes.
fn array_type_name_taken_set(db: &Database) -> std::collections::HashSet<&str> {
    let mut taken: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for k in db.types.keys() {
        taken.insert(k.as_str());
    }
    for k in db.tables.keys() {
        taken.insert(k.rsplit('.').next().unwrap_or(k));
    }
    taken
}

fn array_type_name_with(taken: &std::collections::HashSet<&str>, base: &str) -> String {
    let mut cand = format!("_{}", base);
    while taken.contains(cand.as_str()) {
        cand = format!("_{}", cand);
    }
    cand
}

pub(crate) fn pg_type_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_type_schema();
    // Built once and reused by every array_type_name_with call below
    // instead of being rebuilt per type/table (see array_type_name).
    let taken = array_type_name_taken_set(db);
    let mut names: Vec<&String> = db.types.keys().collect();
    names.sort();
    let mut out: Vec<QRow> = Vec::new();
    for name in names {
        let st = &db.types[name];
        let oid = name_oid(name) as i64;
        let owner = db
            .type_owners
            .get(name)
            .map(|o| role_oid_pub(o) as i64)
            .unwrap_or_else(|| role_oid_pub(&db.db_owner) as i64);
        let (typtype, typlen, typbyval, typalign, typstorage, typnotnull, typbasetype): (
            u8,
            i64,
            bool,
            u8,
            u8,
            bool,
            i64,
        ) = if st.enum_labels.is_some() {
            (b'e', 4, true, b'i', b'p', false, 0)
        } else if let Some(dom) = &st.domain {
            let basetype = match &dom.base_named {
                Some(bn) => name_oid(bn) as i64,
                None => dom.base.oid() as i64,
            };
            let base_is_enum = dom
                .base_named
                .as_deref()
                .and_then(|bn| db.find_type(bn))
                .is_some_and(|b| b.enum_labels.is_some());
            (
                b'd',
                if base_is_enum { 4 } else { -1 },
                base_is_enum,
                b'i',
                b'p',
                dom.not_null,
                basetype,
            )
        } else if st.composite.is_some() {
            (b'c', -1, false, b'd', b'x', false, 0)
        } else if st.range.is_some() {
            (b'r', -1, false, b'i', b'x', false, 0)
        } else {
            (b'b', 0, false, b'i', b'p', false, 0)
        };
        let is_defined = st.like_base.is_some()
            || st.composite.is_some()
            || st.domain.is_some()
            || st.range.is_some()
            || st.enum_labels.is_some();
        out.push(QRow {
            cells: Row::new(vec![
                Value::Int(oid),
                Value::text(name.clone()),
                Value::Int(2200),
                Value::Int(owner),
                Value::SmallInt(typlen as i16),
                Value::Bool(typbyval),
                Value::SingleChar(typtype),
                Value::SingleChar(b'U'),
                Value::Bool(false),
                Value::Bool(is_defined),
                Value::SingleChar(b','),
                Value::Int(0),
                Value::Int(0),
                Value::Int(name_oid(&array_type_name_with(&taken, name)) as i64),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::SingleChar(typalign),
                Value::SingleChar(typstorage),
                Value::Bool(typnotnull),
                Value::Int(typbasetype),
                Value::Int(-1),
                Value::Int(0),
                Value::Int(0),
                Value::Null,
                Value::Null,
                Value::Null,
            ]),
            prov: Vec::new(),
        });
    }
    // v2.54: array-type rows for user types, plus rowtype + array
    // rows for tables (PG19: every relation's composite type and
    // its array type live in pg_type). OIDs use the name_oid
    // scheme, matching type_oid_for_name / array_type_name.
    let array_row = |elem_oid: i64, arr_name: &str, align: u8| QRow {
        cells: Row::new(vec![
            Value::Int(name_oid(arr_name) as i64),
            Value::text(arr_name.to_string()),
            Value::Int(2200),
            Value::Int(role_oid_pub(&db.db_owner) as i64),
            Value::SmallInt(-1),
            Value::Bool(false),
            Value::SingleChar(b'b'),
            Value::SingleChar(b'A'),
            Value::Bool(false),
            Value::Bool(true),
            Value::SingleChar(b','),
            Value::Int(0),
            Value::Int(elem_oid),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::SingleChar(align),
            Value::SingleChar(b'x'),
            Value::Bool(false),
            Value::Int(0),
            Value::Int(-1),
            Value::Int(0),
            Value::Int(0),
            Value::Null,
            Value::Null,
            Value::Null,
        ]),
        prov: Vec::new(),
    };
    for name in db.types.keys() {
        let st = &db.types[name];
        let align = if st.composite.is_some() { b'd' } else { b'i' };
        out.push(array_row(
            name_oid(name) as i64,
            &array_type_name_with(&taken, name),
            align,
        ));
    }
    let mut tnames: Vec<&String> = db.tables.keys().collect();
    tnames.sort();
    for key in tnames {
        let Some(t) = db.tables[key].iter().rev().find(|t| t.dropped_xmax == 0) else {
            continue;
        };
        let base = key.rsplit('.').next().unwrap_or(key);
        let arr = array_type_name_with(&taken, base);
        out.push(QRow {
            cells: Row::new(vec![
                Value::Int(name_oid(base) as i64),
                Value::text(base.to_string()),
                Value::Int(2200),
                Value::Int(role_oid_pub(&t.owner) as i64),
                Value::SmallInt(-1),
                Value::Bool(false),
                Value::SingleChar(b'c'),
                Value::SingleChar(b'U'),
                Value::Bool(false),
                Value::Bool(true),
                Value::SingleChar(b','),
                Value::Int(t.oid as i64),
                Value::Int(0),
                Value::Int(name_oid(&arr) as i64),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::SingleChar(b'd'),
                Value::SingleChar(b'x'),
                Value::Bool(false),
                Value::Int(0),
                Value::Int(-1),
                Value::Int(0),
                Value::Int(0),
                Value::Null,
                Value::Null,
                Value::Null,
            ]),
            prov: Vec::new(),
        });
        out.push(array_row(name_oid(base) as i64, &arr, b'd'));
    }
    (schema, out)
}

/// v1.96: pg_database (PG19 catalogs.sgml column order) — this
/// engine hosts exactly one database, named "postgres" (matching
/// current_catalog()/current_database()).
pub(crate) fn pg_database_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("datname", ColType::Text),
        ("datdba", ColType::Int),
        ("encoding", ColType::Int),
        ("datlocprovider", ColType::SingleChar),
        ("datistemplate", ColType::Bool),
        ("datallowconn", ColType::Bool),
        ("datdattablespace", ColType::Int),
        ("datconnlimit", ColType::Int),
        ("datfrozenxid", ColType::Int),
        ("datminmxid", ColType::Int),
        // v2.21: PG19 order — datcollate/datctype/datlocale/
        // datcollversion sit between datminmxid and datacl. The
        // database provider is libc ('c'), so datlocale is NULL
        // and the libc locale names ride datcollate/datctype.
        ("datcollate", ColType::Text),
        ("datctype", ColType::Text),
        ("datlocale", ColType::Text),
        ("datcollversion", ColType::Text),
        ("datacl", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| qcol("pg_database", n, ty))
    .collect()
}

pub(crate) fn pg_database_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_database_schema();
    let owner_oid = role_oid_pub(&db.db_owner) as i64;
    let datacl = if db.db_acl.is_empty() {
        Value::Null
    } else {
        let items: Vec<String> = db
            .db_acl
            .iter()
            .map(|e| {
                let mut letters = String::new();
                for (c, bit) in [
                    ('C', crate::storage::PRIV_REFERENCES),
                    ('c', crate::storage::PRIV_CONNECT),
                    ('T', crate::storage::PRIV_TRUNCATE),
                ] {
                    if e.privs & bit != 0 {
                        letters.push(c);
                        if e.grant_option & bit != 0 {
                            letters.push('*');
                        }
                    }
                }
                format!(
                    "{}={}/{}",
                    e.role,
                    letters,
                    if e.grantor.is_empty() {
                        db.db_owner.clone()
                    } else {
                        e.grantor.clone()
                    }
                )
            })
            .collect();
        Value::text(format!("{{{}}}", items.join(",")))
    };
    let row = QRow {
        cells: Row::new(vec![
            Value::Int(5),
            Value::text("postgres"),
            Value::Int(owner_oid),
            Value::Int(6),
            Value::SingleChar(b'c'),
            Value::Bool(false),
            Value::Bool(true),
            Value::Int(1663),
            Value::Int(-1),
            Value::Int(700),
            Value::Int(1),
            Value::text("en_US.utf8"),
            Value::text("en_US.utf8"),
            Value::Null,
            Value::Null,
            datacl,
        ]),
        prov: Vec::new(),
    };
    (schema, vec![row])
}

pub(crate) fn pg_stat_activity_scan(
    _db: &Database,
    role: &str,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_stat_activity_schema();
    let mut rows = Vec::new();
    let bg = [
        (101, "checkpointer"),
        (102, "background writer"),
        (103, "walwriter"),
        (104, "autovacuum launcher"),
        (105, "logical replication launcher"),
    ];
    for (pid, btype) in bg {
        let mut cells: Vec<Value> = vec![
            Value::Null,     // datid
            Value::Null,     // datname
            Value::Int(pid), // pid
            Value::Null,     // leader_pid
            Value::Null,     // usesysid
            Value::Null,     // usename
            Value::text(""), // application_name
            Value::Null,     // client_addr
            Value::Null,     // client_hostname
            Value::Null,     // client_port
            Value::Null,     // backend_start
            Value::Null,     // xact_start
            Value::Null,     // query_start
            Value::Null,     // state_change
            Value::Null,     // wait_event_type
            Value::Null,     // wait_event
            Value::Null,     // state
            Value::Null,     // backend_xid
            Value::Null,     // backend_xmin
            Value::Null,     // query_id
            Value::text(""), // query
            Value::text(btype),
        ];
        rows.push(QRow {
            cells: Row::new(std::mem::take(&mut cells)),
            prov: Vec::new(),
        });
    }
    rows.push(QRow {
        cells: Row::new(vec![
            Value::Int(5), // datid (the "postgres" database)
            Value::text("postgres"),
            Value::Int(2000 + (session % 100_000) as i64),
            Value::Null,
            Value::Int(role_oid_pub(role) as i64),
            Value::text(role),
            Value::text(""),
            Value::text("127.0.0.1"),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::text("active"),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::text(""),
            Value::text("client backend"),
        ]),
        prov: Vec::new(),
    });
    (schema, rows)
}

// ---------------------------------------------------------------------------
// v2.04: publication catalog views (PG19 catalog/pg_publication.h,
// catalog/pg_publication_rel.h, catalog/system_views.sql). Virtual
// like pg_class: a real table by the same name takes precedence.
// ---------------------------------------------------------------------------

fn pub_qcols(qual: &str, cols: &[(&str, ColType)]) -> Vec<QCol> {
    cols.iter()
        .map(|(n, ty)| QCol {
            qual: qual.to_string(),
            name: n.to_string(),
            ty: ty.clone(),
            hidden: false,
            src_ord: 0,
        })
        .collect()
}

pub(crate) fn pg_publication_schema() -> Vec<QCol> {
    pub_qcols(
        "pg_publication",
        &[
            ("oid", ColType::Int),
            ("pubname", ColType::Text),
            ("pubowner", ColType::Int),
            ("puballtables", ColType::Bool),
            ("puballsequences", ColType::Bool),
            ("pubinsert", ColType::Bool),
            ("pubupdate", ColType::Bool),
            ("pubdelete", ColType::Bool),
            ("pubtruncate", ColType::Bool),
            ("pubviaroot", ColType::Bool),
            ("pubgencols", ColType::SingleChar),
        ],
    )
}

pub(crate) fn pg_publication_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_publication_schema();
    let mut pubs: Vec<&crate::storage::Publication> = db.publications.values().collect();
    pubs.sort_by_key(|p| p.oid);
    let rows = pubs
        .into_iter()
        .map(|p| QRow {
            cells: Row::new(vec![
                Value::Int(p.oid as i64),
                Value::text(p.name.as_str()),
                Value::Int(crate::exec::role_oid(&p.owner) as i64),
                Value::Bool(p.all_tables),
                Value::Bool(p.all_sequences),
                Value::Bool(p.pubinsert),
                Value::Bool(p.pubupdate),
                Value::Bool(p.pubdelete),
                Value::Bool(p.pubtruncate),
                Value::Bool(p.via_partition_root),
                Value::SingleChar(if p.publish_generated_columns == "stored" {
                    b's'
                } else {
                    b'n'
                }),
            ]),
            prov: Vec::new(),
        })
        .collect();
    (schema, rows)
}

pub(crate) fn pg_publication_rel_schema() -> Vec<QCol> {
    pub_qcols(
        "pg_publication_rel",
        &[
            ("oid", ColType::Int),
            ("prpubid", ColType::Int),
            ("prrelid", ColType::Int),
            ("prexcept", ColType::Bool),
            ("prqual", ColType::Text),
            ("prattrs", ColType::Text),
        ],
    )
}

pub(crate) fn pg_publication_rel_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_publication_rel_schema();
    let mut rows = Vec::new();
    for (oid, pubname, table, except, filter, cols) in publication_rel_entries(db) {
        let Some(p) = db.publications.get(&pubname) else {
            continue;
        };
        let base = table.rsplit('.').next().unwrap_or(&table);
        let relid = db
            .tables
            .keys()
            .find(|k| k.rsplit('.').next().unwrap_or(k).eq_ignore_ascii_case(base))
            .and_then(|k| db.find_table(k, snap, &[own], session))
            .map(|t| t.oid as i64)
            .unwrap_or(0);
        let prattrs = cols.as_ref().and_then(|cs| {
            let t = db
                .tables
                .keys()
                .find(|k| k.rsplit('.').next().unwrap_or(k).eq_ignore_ascii_case(base))
                .and_then(|k| db.find_table(k, snap, &[own], session))?;
            let mut nums = Vec::new();
            for c in cs {
                let pos = t
                    .columns
                    .iter()
                    .position(|(n, _)| n.eq_ignore_ascii_case(c))?;
                nums.push(
                    t.attnums
                        .get(pos)
                        .copied()
                        .unwrap_or(pos as i16 + 1)
                        .to_string(),
                );
            }
            Some(nums.join(" "))
        });
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(oid as i64),
                Value::Int(p.oid as i64),
                Value::Int(relid),
                Value::Bool(except),
                match &filter {
                    Some(f) => Value::text(deparse_filter(f)),
                    None => Value::Null,
                },
                match prattrs {
                    Some(s) => Value::text(s),
                    None => Value::Null,
                },
            ]),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}

pub(crate) fn pg_publication_namespace_schema() -> Vec<QCol> {
    pub_qcols(
        "pg_publication_namespace",
        &[
            ("oid", ColType::Int),
            ("prpubid", ColType::Int),
            ("prnspid", ColType::Int),
        ],
    )
}

pub(crate) fn pg_publication_namespace_scan(db: &Database) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_publication_namespace_schema();
    let mut pubs: Vec<&crate::storage::Publication> = db.publications.values().collect();
    pubs.sort_by_key(|p| p.oid);
    let mut rows = Vec::new();
    let mut idx: u32 = 0;
    for p in pubs {
        for s in &p.schemas {
            idx += 1;
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::Int((611_700 + idx) as i64),
                    Value::Int(p.oid as i64),
                    Value::Int(schema_oid(s) as i64),
                ]),
                prov: Vec::new(),
            });
        }
    }
    (schema, rows)
}

pub(crate) fn pg_publication_tables_schema() -> Vec<QCol> {
    pub_qcols(
        "pg_publication_tables",
        &[
            ("pubname", ColType::Text),
            ("schemaname", ColType::Text),
            ("tablename", ColType::Text),
            ("attnames", ColType::Array(crate::storage::ArrayElem::Text)),
            ("rowfilter", ColType::Text),
        ],
    )
}

pub(crate) fn pg_publication_tables_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_publication_tables_schema();
    let mut pubs: Vec<&crate::storage::Publication> = db.publications.values().collect();
    pubs.sort_by_key(|p| p.oid);
    let mut rows = Vec::new();
    for p in pubs {
        for r in publication_rel_rows(db, snap, own, session, p) {
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::text(p.name.as_str()),
                    Value::text(r.schemaname.as_str()),
                    Value::text(r.tablename.as_str()),
                    Value::Array(Box::new(crate::storage::ArrayVal {
                        elem: crate::storage::ArrayElem::Text,
                        dims: vec![r.attnames.len() as i32],
                        lower: vec![1],
                        elems: r.attnames.iter().map(|a| Value::text(a.as_str())).collect(),
                    })),
                    match &r.filter {
                        Some(f) => Value::text(deparse_filter(f)),
                        None => Value::Null,
                    },
                ]),
                prov: Vec::new(),
            });
        }
    }
    (schema, rows)
}

pub(crate) fn pg_publication_sequences_schema() -> Vec<QCol> {
    pub_qcols(
        "pg_publication_sequences",
        &[
            ("pubname", ColType::Text),
            ("schemaname", ColType::Text),
            ("sequencename", ColType::Text),
        ],
    )
}

pub(crate) fn pg_publication_sequences_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_publication_sequences_schema();
    let mut pubs: Vec<&crate::storage::Publication> = db.publications.values().collect();
    pubs.sort_by_key(|p| p.oid);
    let mut rows = Vec::new();
    for p in pubs {
        if !p.all_sequences {
            continue;
        }
        let mut names: Vec<&String> = db.sequences.keys().collect();
        names.sort();
        for name in names {
            if db.find_sequence(name, snap, own).is_none() {
                continue;
            }
            let (sch, base) = match name.rsplit_once('.') {
                Some((s, b)) => (s.to_string(), b.to_string()),
                None => (
                    db.obj_schema
                        .get(name.as_str())
                        .cloned()
                        .unwrap_or_else(|| "public".to_string()),
                    name.clone(),
                ),
            };
            rows.push(QRow {
                cells: Row::new(vec![
                    Value::text(p.name.as_str()),
                    Value::text(sch.as_str()),
                    Value::text(base.as_str()),
                ]),
                prov: Vec::new(),
            });
        }
    }
    (schema, rows)
}

// ---------------------------------------------------------------------------
// v2.06: pg_constraint (virtual, bounded subset). Synthesized from the
// stored constraint records (checks / uniques / pkey / fks / not-null)
// so catalog introspection — condeferrable, condeferred, conenforced,
// convalidated — resolves. Constraint OIDs are synthetic: assigned
// sequentially in (table, name) scan order from 20000; they are stable
// within a scan but are not a durable identity. confupdtype /
// confdeltype report 'r' for RESTRICT and for NO ACTION alike (the
// engine's FkAction does not distinguish them).
// ---------------------------------------------------------------------------

pub(crate) fn pg_constraint_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("conname", ColType::Text),
        ("connamespace", ColType::Int),
        ("contype", ColType::SingleChar),
        ("condeferrable", ColType::Bool),
        ("condeferred", ColType::Bool),
        ("conenforced", ColType::Bool),
        ("convalidated", ColType::Bool),
        ("conrelid", ColType::Int),
        ("contypid", ColType::Int),
        ("confrelid", ColType::Int),
        ("conindid", ColType::Int),
        ("conparentid", ColType::Int),
        ("confupdtype", ColType::SingleChar),
        ("confdeltype", ColType::SingleChar),
        ("confmatchtype", ColType::SingleChar),
        ("conkey", ColType::Array(ArrayElem::Int)),
        ("confkey", ColType::Array(ArrayElem::Int)),
        // v2.27: appended locality columns (existing indices, e.g.
        // conrelid at 8, are unchanged).
        ("conislocal", ColType::Bool),
        ("coninhcount", ColType::SmallInt),
        ("connoinherit", ColType::Bool),
        ("conbin", ColType::Text),
        // v2.31: PG19 conperiod, appended (existing indices unchanged).
        ("conperiod", ColType::Bool),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_constraint".to_string(),
        name: n.to_string(),
        ty,
        hidden: false,
        src_ord: 0,
    })
    .collect()
}

fn fk_action_char(a: FkAction) -> u8 {
    match a {
        FkAction::Restrict => b'r',
        FkAction::Cascade => b'c',
        FkAction::SetNull => b'n',
        FkAction::SetDefault => b'd',
    }
}

/// v2.43: display name for a flag-only not-null constraint on
/// table `tname`: the stored record's name when one exists;
/// otherwise, for an inherited copy, the name it carries on the
/// ancestor where it is local (recursively); otherwise the local
/// <table>_<column>_not_null synthesis.
fn nn_display_name(
    db: &Database,
    snap: &crate::storage::Snapshot,
    own: u64,
    session: u64,
    tname: &str,
    t: &Table,
    col: &str,
    depth: u32,
) -> String {
    if let Some(rec) = t.checks.iter().find(|c| {
        c.kind == crate::sql::CheckKind::NotNull
            && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col)
    }) {
        return rec.name.clone();
    }
    if depth < 32 {
        let r = super::locality::ConRef::NotNull(col.to_string());
        if !super::locality::con_is_local(db, snap, &[own], session, t, &r) {
            let mut parents: Vec<String> = t.inherits.clone();
            if let Some(pp) = t.partition.as_ref().and_then(|p| p.parent.clone()) {
                parents.push(pp);
            }
            for pname in &parents {
                if let Some(pt) = db.find_table(pname, snap, &[own], session) {
                    if super::locality::parent_carries(pt, &r, true) {
                        return nn_display_name(db, snap, own, session, pname, pt, col, depth + 1);
                    }
                }
            }
        }
    }
    let bare = tname.rsplit('.').next().unwrap_or(tname);
    format!("{}_{}_not_null", bare, col)
}

pub(crate) fn pg_constraint_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_constraint_schema();
    let mut rows = Vec::new();
    // v2.27: (table name, constraint reference) per emitted row, for
    // the conparentid second pass below.
    let mut meta: Vec<(String, super::locality::ConRef)> = Vec::new();
    // v2.55: row indices of referenced-side FK clones — their
    // conparentid is set at emission; the second pass must not
    // overwrite it.
    let mut ref_clone_rows: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    if let Some(tmps) = db.temp_tables.get(&session) {
        let mut tnames: Vec<&String> = tmps.keys().collect();
        tnames.sort();
        names.extend(tnames);
    }
    let mut next_oid: i64 = 20000;
    let mut mk = |cells: Vec<Value>| {
        let mut full = vec![Value::Int(next_oid)];
        next_oid += 1;
        full.extend(cells);
        QRow {
            cells: Row::new(full),
            prov: Vec::new(),
        }
    };
    let attnums = |t: &Table, cols: &[String]| -> Vec<i64> {
        cols.iter()
            .map(|c| t.column_index(c).map(|i| (i + 1) as i64).unwrap_or(0))
            .collect()
    };
    for name in names {
        let Some(t) = db.find_table(name, snap, &[own], session) else {
            continue;
        };
        let relid = Value::Int(t.oid as i64);
        // v2.27: locality triple for one constraint reference:
        // (conislocal, coninhcount, conbin text for CHECK-like rows).
        let loc =
            |r: &super::locality::ConRef, bin: Option<String>| -> (bool, i64, Option<String>) {
                (
                    super::locality::con_is_local(db, snap, &[own], session, t, r),
                    super::locality::con_inhcount(db, snap, &[own], session, t, r),
                    bin,
                )
            };
        // v2.07: the builder takes (condeferrable, condeferred) too —
        // UNIQUE/PK rows now report their real stored flags. v2.27:
        // and the locality tail (conislocal, coninhcount,
        // connoinherit, conbin); conparentid is filled by the second
        // pass (placeholder 0 here).
        let plain = |contype: u8,
                     cname: &str,
                     deferrable: bool,
                     deferred: bool,
                     enforced: bool,
                     validated: bool,
                     conkey: Vec<i64>,
                     lc: (bool, i64, Option<String>),
                     noinherit: bool,
                     period: bool|
         -> Vec<Value> {
            vec![
                Value::text(cname),
                Value::Int(2200),
                Value::SingleChar(contype),
                Value::Bool(deferrable),
                Value::Bool(deferred),
                Value::Bool(enforced),
                Value::Bool(validated),
                relid.clone(),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::SingleChar(b'a'),
                Value::SingleChar(b'a'),
                Value::SingleChar(b's'),
                int_array(conkey),
                Value::Null,
                Value::Bool(lc.0),
                Value::Int(lc.1),
                Value::Bool(noinherit),
                match lc.2 {
                    Some(b) => Value::text(b),
                    None => Value::Null,
                },
                Value::Bool(period),
            ]
        };
        if let Some(pk) = &t.pkey {
            let r = super::locality::ConRef::PKey(pk.cols.clone());
            let lc = loc(&r, None);
            // v2.43: PG19 index.c — an index constraint with no
            // parent constraint is connoinherit=true (PK/UNIQUE do
            // not descend via INHERITS, only via the partition
            // tree, where the copy has a parent constraint).
            let pk_noinherit = lc.0;
            rows.push(mk(plain(
                b'p',
                &pk.name,
                pk.deferrable,
                pk.initially_deferred,
                true,
                true,
                attnums(t, &pk.cols),
                lc,
                pk_noinherit,
                pk.without_overlaps,
            )));
            meta.push((name.to_string(), r));
        }
        for u in &t.uniques {
            let r = super::locality::ConRef::Unique(u.cols.clone());
            let lc = loc(&r, None);
            // v2.43: same PG19 index-constraint rule as the pkey.
            let uq_noinherit = lc.0;
            rows.push(mk(plain(
                b'u',
                &u.name,
                u.deferrable,
                u.initially_deferred,
                true,
                true,
                attnums(t, &u.cols),
                lc,
                uq_noinherit,
                u.without_overlaps,
            )));
            meta.push((name.to_string(), r));
        }
        // v2.44: EXCLUDE constraint rows (PG19 contype 'x'). The
        // conkey is the attnums of the plain-column elements only
        // (expression elements contribute none, like PG's
        // index-column-only conkey); exclusion constraints are
        // never inherited, so conislocal = true / coninhcount = 0
        // and connoinherit follows the index-constraint rule.
        for x in &t.excls {
            let r = super::locality::ConRef::Excl(x.name.clone());
            let lc = loc(&r, None);
            let conkey: Vec<i64> = x
                .elems
                .iter()
                .filter_map(|e| match &e.expr {
                    Expr::Column { name, .. } => t.column_index(name).map(|i| (i + 1) as i64),
                    _ => None,
                })
                .collect();
            let x_noinherit = lc.0;
            rows.push(mk(plain(
                b'x',
                &x.name,
                x.deferrable,
                x.initially_deferred,
                true,
                true,
                conkey,
                lc,
                x_noinherit,
                false,
            )));
            meta.push((name.to_string(), r));
        }
        for c in &t.checks {
            let contype = match c.kind {
                crate::sql::CheckKind::Check => b'c',
                crate::sql::CheckKind::NotNull => b'n',
            };
            let r = super::locality::ConRef::of_check(c);
            // v2.27: CHECK rows carry the deparsed expression in
            // conbin (pg_get_expr is the identity in this engine);
            // NOT NULL rows carry theirs too (PG19). Their conkey is
            // the column attnum; plain CHECK conkey stays empty.
            // v2.43: PG19's conbin deparse parenthesizes the
            // whole expression exactly once; our deparser already
            // parenthesizes binary/IS NULL expressions, so only
            // wrap when it did not (was: unconditional wrap, which
            // produced ((aa IS NOT NULL)) for pg_get_expr).
            let deparsed = crate::exec::publication::deparse_filter(&c.expr);
            let bin = Some(if deparsed.starts_with('(') {
                deparsed
            } else {
                format!("({})", deparsed)
            });
            let lc = loc(&r, bin);
            let conkey = match c.kind {
                crate::sql::CheckKind::NotNull => crate::sql::check_expr_column(&c.expr)
                    .map(|col| attnums(t, &[col]))
                    .unwrap_or_default(),
                crate::sql::CheckKind::Check => Vec::new(),
            };
            rows.push(mk(plain(
                contype,
                &c.name,
                false,
                false,
                c.enforced,
                !c.not_valid,
                conkey,
                lc,
                c.no_inherit,
                false,
            )));
            meta.push((name.to_string(), r));
        }
        // v2.27: NOT NULL rows for flag-only columns (no named
        // NotNull CheckDef) — PG19 has a pg_constraint 'n' row for
        // EVERY not-null column, named <table>_<column>_not_null.
        for (i, (col_name, _)) in t.columns.iter().enumerate() {
            if !t.not_null.get(i).copied().unwrap_or(false) {
                continue;
            }
            let covered = t.checks.iter().any(|c| {
                c.kind == crate::sql::CheckKind::NotNull
                    && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col_name.as_str())
            });
            if covered {
                continue;
            }
            let r = super::locality::ConRef::NotNull(col_name.clone());
            let expr = crate::sql::Expr::IsNull {
                expr: Box::new(crate::sql::Expr::Column {
                    table: None,
                    name: col_name.clone(),
                }),
                neg: true,
            };
            let deparsed = crate::exec::publication::deparse_filter(&expr);
            let bin = Some(if deparsed.starts_with('(') {
                deparsed
            } else {
                format!("({})", deparsed)
            });
            let lc = loc(&r, bin);
            // v2.43: an inherited not-null copy keeps the name the
            // constraint carries where it is defined (PG clones the
            // parent's pg_constraint row); only a local definition
            // is named <table>_<column>_not_null.
            let nn_name = nn_display_name(db, snap, own, session, name, t, col_name, 0);
            rows.push(mk(plain(
                b'n',
                &nn_name,
                false,
                false,
                true,
                true,
                attnums(t, &[col_name.clone()]),
                lc,
                false,
                false,
            )));
            meta.push((name.to_string(), r));
        }
        // v2.09: a pure constraint trigger (no same-named stored
        // constraint) gets a contype-'t' pg_constraint row, like PG
        // (constraint triggers create a pg_constraint entry whose
        // oid pg_trigger.tgconstraint points at).
        for tr in &t.triggers {
            if !tr.is_constraint {
                continue;
            }
            let dup = t.pkey.as_ref().is_some_and(|p| p.name == tr.name)
                || t.uniques.iter().any(|u| u.name == tr.name)
                || t.checks.iter().any(|c| c.name == tr.name)
                || t.fks.iter().any(|f| f.name == tr.name);
            if dup {
                continue;
            }
            let confrelid = match &tr.constr_rel {
                Some(cr) => db
                    .find_table(cr, snap, &[own], session)
                    .map(|ct| ct.oid as i64)
                    .unwrap_or(0),
                None => 0,
            };
            rows.push(mk(vec![
                Value::text(tr.name.clone()),
                Value::Int(2200),
                Value::SingleChar(b't'),
                Value::Bool(tr.deferrable),
                Value::Bool(tr.initially_deferred),
                Value::Bool(tr.enforced),
                Value::Bool(true),
                relid.clone(),
                Value::Int(0),
                Value::Int(confrelid),
                Value::Int(0),
                Value::Int(0),
                Value::SingleChar(b'a'),
                Value::SingleChar(b'a'),
                Value::SingleChar(b's'),
                int_array(Vec::new()),
                Value::Null,
                Value::Bool(true),
                Value::Int(0),
                Value::Bool(false),
                Value::Null,
                Value::Bool(false),
            ]));
            meta.push((
                name.to_string(),
                super::locality::ConRef::Check(tr.name.clone()),
            ));
        }
        for f in &t.fks {
            let (confrelid, confkey) = match db.find_table(&f.ref_table, snap, &[own], session) {
                Some(pt) => {
                    let mut ref_cols = if f.ref_cols.is_empty() {
                        pt.pkey.as_ref().map(|p| p.cols.clone()).unwrap_or_default()
                    } else {
                        f.ref_cols.clone()
                    };
                    // v2.31: confkey carries the PERIOD attnum last.
                    if let Some(rpc) = &f.ref_period_col {
                        if !ref_cols.contains(rpc) {
                            ref_cols.push(rpc.clone());
                        }
                    }
                    (pt.oid as i64, int_array(attnums(pt, &ref_cols)))
                }
                None => (0, Value::Null),
            };
            // v2.31: conkey carries the PERIOD attnum last.
            let mut conkey_cols = f.cols.clone();
            if let Some(pc) = &f.period_col {
                if !conkey_cols.contains(pc) {
                    conkey_cols.push(pc.clone());
                }
            }
            let r = super::locality::ConRef::Fk(f.cols.clone(), f.ref_table.clone());
            let lc = loc(&r, None);
            let fk_cells =
                |cname: &str, confrelid_v: i64, confkey_v: Value, parent_v: i64| -> Vec<Value> {
                    vec![
                        Value::text(cname.to_string()),
                        Value::Int(2200),
                        Value::SingleChar(b'f'),
                        Value::Bool(f.deferrable),
                        Value::Bool(f.initially_deferred),
                        Value::Bool(f.enforced),
                        // v2.48: PG19 invariant — a NOT ENFORCED
                        // constraint is never convalidated (created with
                        // skip_validation = !is_enforced, tablecmds.c;
                        // enforceability ALTERs set convalidated :=
                        // is_enforced).
                        Value::Bool(f.enforced && !f.not_valid),
                        relid.clone(),
                        Value::Int(0),
                        Value::Int(confrelid_v),
                        Value::Int(0),
                        Value::Int(parent_v),
                        Value::SingleChar(fk_action_char(f.on_update)),
                        Value::SingleChar(fk_action_char(f.on_delete)),
                        Value::SingleChar(if f.match_full { b'f' } else { b's' }),
                        int_array(attnums(t, &conkey_cols)),
                        confkey_v,
                        Value::Bool(lc.0),
                        Value::Int(lc.1),
                        Value::Bool(false),
                        Value::Null,
                        Value::Bool(f.period_col.is_some()),
                    ]
                };
            rows.push(mk(fk_cells(&f.name, confrelid, confkey.clone(), 0)));
            let root_oid = match rows.last().map(|r| &r.cells[0]) {
                Some(Value::Int(o)) => *o,
                _ => 0,
            };
            meta.push((name.to_string(), r.clone()));
            // v2.55: PG19 models an FK referencing a PARTITIONED
            // table as the root row plus one clone row per referenced
            // partition (conrelid stays the FK table, confrelid names
            // the partition). The clones are STORED on the FK
            // (addFkRecurseReferenced naming: uniquified against the
            // referencing relation's namespace, conparentid chaining
            // through the parent partition's clone) — see
            // FkDef::ref_clones and its maintenance in constraint.rs.
            // Clones whose partition has left the referenced tree are
            // filtered defensively.
            if f.is_local && !f.ref_clones.is_empty() {
                let mut name_oid: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                name_oid.insert(f.name.clone(), root_oid);
                for (part_key, clone_name, parent_name) in &f.ref_clones {
                    let Some(pt) = db.find_table(part_key, snap, &[own], session) else {
                        continue;
                    };
                    let mut ref_cols = if f.ref_cols.is_empty() {
                        pt.pkey.as_ref().map(|p| p.cols.clone()).unwrap_or_default()
                    } else {
                        f.ref_cols.clone()
                    };
                    if let Some(rpc) = &f.ref_period_col {
                        if !ref_cols.contains(rpc) {
                            ref_cols.push(rpc.clone());
                        }
                    }
                    let clone_confkey = int_array(attnums(pt, &ref_cols));
                    let parent_oid = name_oid.get(parent_name).copied().unwrap_or(root_oid);
                    rows.push(mk(fk_cells(
                        clone_name,
                        pt.oid as i64,
                        clone_confkey,
                        parent_oid,
                    )));
                    let clone_oid = match rows.last().map(|r| &r.cells[0]) {
                        Some(Value::Int(o)) => *o,
                        _ => 0,
                    };
                    name_oid.insert(clone_name.clone(), clone_oid);
                    ref_clone_rows.insert(meta.len());
                    meta.push((name.to_string(), r.clone()));
                }
            }
        }
    }
    // v2.27: conparentid second pass — a partition child's row points
    // at the matching constraint row on its partition parent (plain
    // INHERITS links stay 0, as in PG19). Parent rows are located by
    // stored name, or (for not-null) by column.
    let snapshot: Vec<(String, super::locality::ConRef, i64, i64)> = meta
        .iter()
        .enumerate()
        .map(|(i, (tn, r))| {
            let oid = match &rows[i].cells[0] {
                Value::Int(v) => *v,
                _ => 0,
            };
            let relid = match &rows[i].cells[8] {
                Value::Int(v) => *v,
                _ => 0,
            };
            (tn.clone(), r.clone(), oid, relid)
        })
        .collect();
    for i in 0..meta.len() {
        if ref_clone_rows.contains(&i) {
            continue;
        }
        let (tname, r) = &meta[i];
        let Some(t) = db.find_table(tname, snap, &[own], session) else {
            continue;
        };
        let Some(pname) = t.partition.as_ref().and_then(|p| p.parent.clone()) else {
            continue;
        };
        let Some(pt) = db.find_table(&pname, snap, &[own], session) else {
            continue;
        };
        if !super::locality::parent_carries(pt, r, true) {
            continue;
        }
        let parent_oid = snapshot.iter().find_map(|(tn, pr, oid, relid)| {
            // v2.55: meta table names are storage keys; the child's
            // parent pointer is the as-written spelling — compare in
            // storage-key space.
            if db.table_storage_key(tn) != db.table_storage_key(&pname) || *relid != pt.oid as i64 {
                return None;
            }
            let name_match =
                super::locality::con_stored_name(pt, pr) == super::locality::con_stored_name(pt, r);
            let nn_match = matches!(
                (pr, r),
                (
                    super::locality::ConRef::NotNull(a),
                    super::locality::ConRef::NotNull(b)
                ) if a == b
            );
            let shape_match = pr == r;
            if name_match || nn_match || shape_match {
                Some(*oid)
            } else {
                None
            }
        });
        if let Some(po) = parent_oid {
            if po != 0 {
                let mut cells: Vec<Value> = rows[i].cells.iter().cloned().collect();
                cells[12] = Value::Int(po);
                rows[i].cells = Row::new(cells);
            }
        }
    }
    // v2.31: conindid for WITHOUT OVERLAPS PK/UNIQUE rows points at
    // the backing GiST exclusion index (PG19 sets conindid for
    // every constraint-backed index; this engine historically
    // reports 0, and only the WO family is wired because the
    // without_overlaps suite reads pg_get_indexdef(conindid)).
    {
        let oids = index_oid_map(db, snap, own, session);
        for (i, (tname, _)) in meta.iter().enumerate() {
            let (Some(t), Value::Text(cname), Value::SingleChar(ct)) = (
                db.find_table(tname, snap, &[own], session),
                &rows[i].cells[1],
                &rows[i].cells[3],
            ) else {
                continue;
            };
            if !matches!(ct, b'p' | b'u' | b'x') {
                continue;
            }
            let wo = match ct {
                b'p' => t
                    .pkey
                    .as_ref()
                    .is_some_and(|pk| pk.name.as_str() == &**cname && pk.without_overlaps),
                // v2.44: every EXCLUDE row's conindid is its
                // backing index (PG19 sets it for all exclusion
                // constraints).
                b'x' => t.excls.iter().any(|x| x.name.as_str() == &**cname),
                _ => t
                    .uniques
                    .iter()
                    .any(|u| u.name.as_str() == &**cname && u.without_overlaps),
            };
            if !wo {
                continue;
            }
            let is_child = t.partition.as_ref().is_some_and(|p| p.parent.is_some());
            // v2.44: exclusion backing indexes carry the
            // constraint name verbatim.
            let ix_name = if *ct == b'x' {
                cname.to_string()
            } else if *ct == b'p' {
                match t.pkey.as_ref().filter(|pk| pk.name.as_str() == &**cname) {
                    Some(pk) => super::partition::constraint_index_name(tname, pk, true, is_child),
                    None => cname.to_string(),
                }
            } else {
                match t.uniques.iter().find(|u| u.name.as_str() == &**cname) {
                    Some(u) => super::partition::constraint_index_name(tname, u, false, is_child),
                    None => cname.to_string(),
                }
            };
            if let Some(oid) = oids.get(&ix_name) {
                let mut cells: Vec<Value> = rows[i].cells.iter().cloned().collect();
                cells[11] = Value::Int(*oid);
                rows[i].cells = Row::new(cells);
            }
        }
    }
    (schema, rows)
}

// ---------------------------------------------------------------------------
// v2.09: pg_trigger (virtual). Synthesized from the stored TriggerDefs
// (Table.triggers) so catalog introspection — tgdeferrable,
// tginitdeferred, tgconstraint, tgparentid — resolves. Trigger OIDs
// are synthetic: assigned sequentially in (table, trigger) scan order
// from 30000, stable within a scan only (same discipline as
// pg_constraint's 20000 range). A trigger on a partitioned table also
// emits one cloned row per descendant leaf with tgparentid pointing
// at the parent's row (PG19 clones triggers onto partitions).
// tgtype uses the PG19 bit layout (catalog/pg_trigger.h): ROW=1,
// BEFORE=2, INSERT=4, DELETE=8, UPDATE=16, TRUNCATE=32.
// ---------------------------------------------------------------------------

pub(crate) fn pg_trigger_schema() -> Vec<QCol> {
    [
        ("oid", ColType::Int),
        ("tgrelid", ColType::Int),
        ("tgparentid", ColType::Int),
        ("tgname", ColType::Text),
        ("tgfoid", ColType::Int),
        ("tgtype", ColType::SmallInt),
        ("tgenabled", ColType::SingleChar),
        ("tgisinternal", ColType::Bool),
        ("tgconstrrelid", ColType::Int),
        ("tgconstrindid", ColType::Int),
        ("tgconstraint", ColType::Int),
        ("tgdeferrable", ColType::Bool),
        ("tginitdeferred", ColType::Bool),
        ("tgnargs", ColType::SmallInt),
        ("tgattr", ColType::Array(ArrayElem::Int)),
        ("tgargs", ColType::Bytea),
        ("tgqual", ColType::Text),
        ("tgoldtable", ColType::Text),
        ("tgnewtable", ColType::Text),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_trigger".to_string(),
        name: n.to_string(),
        ty,
        hidden: false,
        src_ord: 0,
    })
    .collect()
}

/// The pg_trigger tgtype bitmask for a stored definition.
pub(crate) fn trigger_tgtype(tr: &crate::sql::TriggerDef) -> i64 {
    let mut t: i64 = 0;
    if tr.for_each_row {
        t |= 1; // TRIGGER_TYPE_ROW
    }
    if tr.timing == crate::sql::TriggerTiming::Before {
        t |= 2; // TRIGGER_TYPE_BEFORE (AFTER is 0)
    }
    if tr.timing == crate::sql::TriggerTiming::InsteadOf {
        t |= 64; // TRIGGER_TYPE_INSTEAD
    }
    if (tr.events & crate::sql::trig_event::INSERT) != 0 {
        t |= 4;
    }
    if (tr.events & crate::sql::trig_event::DELETE) != 0 {
        t |= 8;
    }
    if (tr.events & crate::sql::trig_event::UPDATE) != 0 {
        t |= 16;
    }
    if (tr.events & crate::sql::trig_event::TRUNCATE) != 0 {
        t |= 32;
    }
    t
}

/// One materialized pg_trigger row before OID assignment:
/// (table name, table, definition, parent trigger name or None).
type TrigRowSrc = (String, Table, crate::sql::TriggerDef, Option<String>);

fn collect_trigger_rows(db: &Database, snap: &Snapshot, own: u64, session: u64) -> Vec<TrigRowSrc> {
    let mut out: Vec<TrigRowSrc> = Vec::new();
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    if let Some(tmps) = db.temp_tables.get(&session) {
        let mut tnames: Vec<&String> = tmps.keys().collect();
        tnames.sort();
        names.extend(tnames);
    }
    // Descendants of each partitioned table (for cloned rows).
    fn descendants(
        db: &Database,
        snap: &Snapshot,
        own: u64,
        session: u64,
        root: &str,
        depth: usize,
        out: &mut Vec<String>,
    ) {
        if depth > 32 {
            return;
        }
        if let Some(t) = db.find_table(root, snap, &[own], session) {
            if let Some(pi) = &t.partition {
                for c in &pi.children {
                    out.push(c.clone());
                    descendants(db, snap, own, session, c, depth + 1, out);
                }
            }
        }
    }
    // v2.72: a temp table shadowing a public table of the same name
    // appears in BOTH name lists and resolves (temp-first) to the
    // same table both times — without this dedupe every trigger row
    // is emitted twice (the alter_table pg_trigger FK probes got 24
    // rows for 12 in any context where a public namesake exists).
    let mut seen_oids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for name in &names {
        let Some(t) = db.find_table(name, snap, &[own], session) else {
            continue;
        };
        if !seen_oids.insert(t.oid) {
            continue;
        }
        for tr in &t.triggers {
            out.push((name.to_string(), t.clone(), tr.clone(), None));
        }
        if t.partition.is_some() && !t.triggers.is_empty() {
            let mut desc = Vec::new();
            descendants(db, snap, own, session, name, 0, &mut desc);
            desc.sort();
            desc.dedup();
            for d in desc {
                if d == **name {
                    continue;
                }
                let Some(dt) = db.find_table(&d, snap, &[own], session) else {
                    continue;
                };
                for tr in &t.triggers {
                    out.push((d.clone(), dt.clone(), tr.clone(), Some(tr.name.clone())));
                }
            }
        }
    }
    // v2.14: triggers on views (INSTEAD OF / statement triggers).
    // Views have no stored OID in this engine; tgrelid uses a
    // synthetic 95000+ slot by sorted view-name order (stable within
    // a scan, like the other synthetic catalog OIDs).
    let mut vnames: Vec<&String> = db.views.keys().collect();
    vnames.sort();
    for (vi, vname) in vnames.iter().enumerate() {
        let Some(v) = db.find_view(vname, snap, own) else {
            continue;
        };
        if v.triggers.is_empty() {
            continue;
        }
        let mut synth = crate::storage::Table::new(Vec::new(), 0);
        synth.oid = 95000 + vi as u32;
        for tr in &v.triggers {
            out.push((vname.to_string(), synth.clone(), tr.clone(), None));
        }
    }
    out
}

pub(crate) fn pg_trigger_scan(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_trigger_schema();
    // The pg_constraint synthetic-OID map, so tgconstraint points at
    // the very row pg_constraint emits for the same (table, name).
    let (_, con_rows) = pg_constraint_scan(db, snap, own, session);
    // Build (relid, conname) -> oid from the constraint scan rows:
    // row layout is [oid, conname, connamespace, contype, ...,
    // conrelid at index 8].
    let mut con_map: std::collections::HashMap<(i64, String), i64> =
        std::collections::HashMap::new();
    for r in &con_rows {
        if let (Value::Int(oid), Value::Text(cn), Value::Int(relid)) =
            (&r.cells[0], &r.cells[1], &r.cells[8])
        {
            con_map.insert((*relid, cn.to_string()), *oid);
        }
    }
    // Function OIDs: synthetic, by first-seen order in the function
    // registry (name-sorted for determinism), from 40000.
    let mut fn_names: Vec<&String> = db.functions.keys().collect();
    fn_names.sort();
    let fn_oid_of = |fname: &str| -> i64 {
        fn_names
            .iter()
            .position(|n| n.as_str() == fname)
            .map(|i| 40000 + i as i64)
            .unwrap_or_else(|| {
                // v2.14: builtin trigger functions carry their real
                // PG19 pg_proc OIDs.
                match fname {
                    "suppress_redundant_updates_trigger" => 1291,
                    // v2.60: PG19 pg_proc OIDs for the tsvector
                    // update trigger functions.
                    "tsvector_update_trigger" => 3752,
                    "tsvector_update_trigger_column" => 3753,
                    _ => 0,
                }
            })
    };
    let src = collect_trigger_rows(db, snap, own, session);
    // First pass: assign OIDs; remember each (table, trigger) parent's
    // OID for tgparentid on cloned rows.
    let mut oids: Vec<i64> = Vec::with_capacity(src.len());
    let mut oid_of: std::collections::HashMap<(String, String), i64> =
        std::collections::HashMap::new();
    for (i, (tname, _, tr, parent)) in src.iter().enumerate() {
        let oid = 30000 + i as i64;
        oids.push(oid);
        if parent.is_none() {
            oid_of.insert((tname.clone(), tr.name.clone()), oid);
        }
    }
    let mut rows = Vec::new();
    for (i, (tname, t, tr, parent)) in src.iter().enumerate() {
        let relid = t.oid as i64;
        let tgparentid = match parent {
            Some(pname) => {
                // The parent's own row lives on the partitioned
                // ancestor; find it by walking up: the ancestor is
                // the (only) table whose trigger set contains pname
                // and which has this table in its tree. We recorded
                // parents in scan order — the defining table is the
                // one whose non-cloned row for pname has this table
                // as a descendant; use the first such OID.
                let mut found = 0;
                for (j, (pt, _, ptr, pp)) in src.iter().enumerate() {
                    if pp.is_none() && &ptr.name == pname && pt != tname {
                        found = oids[j];
                        break;
                    }
                }
                found
            }
            None => 0,
        };
        let constr_relid = match &tr.constr_rel {
            Some(cr) => db
                .find_table(cr, snap, &[own], session)
                .map(|ct| ct.oid as i64)
                .unwrap_or(0),
            None => 0,
        };
        // tgconstraint: for constraint triggers, the pg_constraint
        // row of the same name on the trigger's table (an FK with
        // the same name, or the synthesized contype-'t' row that
        // pg_constraint_scan emits for a pure constraint trigger).
        let tgconstraint = if tr.is_constraint {
            let def_relid = if parent.is_some() { relid } else { relid };
            con_map
                .get(&(def_relid, tr.name.clone()))
                .copied()
                .unwrap_or(0)
        } else {
            0
        };
        let tgattr: Vec<i64> = tr
            .update_cols
            .iter()
            .map(|c| t.column_index(c).map(|ix| (ix + 1) as i64).unwrap_or(0))
            .collect();
        rows.push(QRow {
            cells: Row::new(vec![
                Value::Int(oids[i]),
                Value::Int(relid),
                Value::Int(tgparentid),
                Value::text(tr.name.clone()),
                Value::Int(fn_oid_of(&tr.function)),
                Value::Int(trigger_tgtype(tr)),
                Value::SingleChar(tr.tgenabled),
                Value::Bool(false),
                Value::Int(constr_relid),
                Value::Int(0),
                Value::Int(tgconstraint),
                Value::Bool(tr.deferrable),
                Value::Bool(tr.initially_deferred),
                Value::Int(tr.args.len() as i64),
                int_array(tgattr),
                Value::Null,
                Value::Null,
                // v2.14: tgqual stays NULL; tgnewtable/tgoldtable
                // carry the REFERENCING names.
                match &tr.old_table {
                    Some(n) => Value::text(n.clone()),
                    None => Value::Null,
                },
                match &tr.new_table {
                    Some(n) => Value::text(n.clone()),
                    None => Value::Null,
                },
            ]),
            prov: Vec::new(),
        });
    }
    // v2.15: RI (foreign key) triggers. PG creates four internal
    // AFTER ROW triggers per enforced FK (trigger.c
    // CreateTrigStmt for RI): on the child, RI_FKey_check_ins
    // (tgtype 5) and RI_FKey_check_upd (17), named
    // RI_ConstraintTrigger_c_<conoid>; on the referenced table,
    // the action triggers (tgtype 9 DELETE, 17 UPDATE), named
    // RI_ConstraintTrigger_a_<conoid>. NOT ENFORCED FKs have none
    // (dropping enforcement drops the triggers). Partition clones
    // of the FK (stored on each leaf) emit their own rows, with
    // the parent side landing on every leaf of a partitioned
    // referenced table as PG does.
    {
        // PG19 pg_proc OIDs of the RI trigger functions.
        fn ri_fnoid(action: crate::sql::FkAction, is_update: bool, no_action: bool) -> i64 {
            use crate::sql::FkAction::*;
            match (action, is_update) {
                // v2.72: FkAction::Restrict conflates explicit RESTRICT
                // with NO ACTION (the parser default); FkDef records
                // which one was written (on_*_no_action), and PG gives
                // them different RI functions (restrict 1648/1649,
                // noaction 1654/1655).
                (Restrict, false) => {
                    if no_action {
                        1654
                    } else {
                        1648
                    }
                }
                (Restrict, true) => {
                    if no_action {
                        1655
                    } else {
                        1649
                    }
                }
                (Cascade, false) => 1646,
                (Cascade, true) => 1647,
                (SetNull, false) => 1650,
                (SetNull, true) => 1651,
                (SetDefault, false) => 1652,
                (SetDefault, true) => 1653,
            }
        }
        let mut tnames: Vec<&String> = db.tables.keys().collect();
        tnames.sort();
        if let Some(tmps) = db.temp_tables.get(&session) {
            let mut tt: Vec<&String> = tmps.keys().collect();
            tt.sort();
            tnames.extend(tt);
        }
        let mut next_oid = 30000 + src.len() as i64;
        // (child table, conname, side+tgtype) -> oid, for tgparentid.
        let mut ri_oid_of: std::collections::HashMap<(String, String, i64), i64> =
            std::collections::HashMap::new();
        // v2.72: same temp-shadowing dedupe as collect_trigger_rows.
        let mut ri_seen_oids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for tname in &tnames {
            let Some(t) = db.find_table(tname, snap, &[own], session) else {
                continue;
            };
            if !ri_seen_oids.insert(t.oid) {
                continue;
            }
            for fk in &t.fks {
                if !fk.enforced {
                    continue;
                }
                let Some(con_oid) = con_map.get(&(t.oid as i64, fk.name.clone())).copied() else {
                    continue;
                };
                let Some(rt) = db.find_table(&fk.ref_table, snap, &[own], session) else {
                    continue;
                };
                // Tables receiving the parent-side (a_) triggers:
                // the referenced table plus, when partitioned, its
                // descendant leaves.
                let mut parent_tables: Vec<(String, i64)> =
                    vec![(fk.ref_table.clone(), rt.oid as i64)];
                if rt.partition.is_some() {
                    let mut desc = Vec::new();
                    // reuse the descendants walk via partition tree
                    let mut stack: Vec<String> = rt
                        .partition
                        .as_ref()
                        .map(|p| p.children.clone())
                        .unwrap_or_default();
                    while let Some(cn) = stack.pop() {
                        if let Some(ct) = db.find_table(&cn, snap, &[own], session) {
                            desc.push((cn.clone(), ct.oid as i64));
                            if let Some(cp) = &ct.partition {
                                stack.extend(cp.children.iter().cloned());
                            }
                        }
                    }
                    desc.sort();
                    desc.dedup();
                    parent_tables.extend(desc);
                }
                let is_clone = t.partition.as_ref().is_some_and(|p| p.parent.is_some());
                // The root ancestor table (walk the parent chain).
                let parent_root = {
                    let mut cur = tname.to_string();
                    let mut root = None;
                    for _ in 0..32 {
                        match db
                            .find_table(&cur, snap, &[own], session)
                            .and_then(|ct| ct.partition.as_ref())
                            .and_then(|p| p.parent.clone())
                        {
                            Some(par) => {
                                root = Some(par.clone());
                                cur = par;
                            }
                            None => break,
                        }
                    }
                    root
                };
                let emit =
                    |rows: &mut Vec<QRow>,
                     next_oid: &mut i64,
                     ri_oid_of: &mut std::collections::HashMap<(String, String, i64), i64>,
                     relid: i64,
                     relname: &str,
                     suffix: char,
                     tgtype: i64,
                     tgfoid: i64,
                     constr_relid: i64,
                     tgdeferrable: bool,
                     tginitdeferred: bool| {
                        let oid = *next_oid;
                        *next_oid += 1;
                        let tgparentid = if is_clone && suffix == 'c' {
                            parent_root
                                .as_ref()
                                .and_then(|root| {
                                    ri_oid_of
                                        .get(&(root.clone(), fk.name.clone(), tgtype))
                                        .copied()
                                })
                                .unwrap_or(0)
                        } else {
                            0
                        };
                        if !is_clone && suffix == 'c' {
                            ri_oid_of.insert((relname.to_string(), fk.name.clone(), tgtype), oid);
                        }
                        rows.push(QRow {
                            cells: Row::new(vec![
                                Value::Int(oid),
                                Value::Int(relid),
                                Value::Int(tgparentid),
                                Value::text(format!("RI_ConstraintTrigger_{}_{}", suffix, con_oid)),
                                Value::Int(tgfoid),
                                Value::Int(tgtype),
                                Value::SingleChar(b'O'),
                                Value::Bool(true),
                                Value::Int(constr_relid),
                                Value::Int(0),
                                Value::Int(con_oid),
                                Value::Bool(tgdeferrable),
                                Value::Bool(tginitdeferred),
                                Value::Int(0),
                                int_array(Vec::new()),
                                Value::Null,
                                Value::Null,
                                Value::Null,
                                Value::Null,
                            ]),
                            prov: Vec::new(),
                        });
                    };
                // Child side: check_ins (5), check_upd (17). PG19
                // createForeignKeyCheckTriggers: the check triggers
                // inherit the constraint's deferrability verbatim.
                emit(
                    &mut rows,
                    &mut next_oid,
                    &mut ri_oid_of,
                    t.oid as i64,
                    tname,
                    'c',
                    5,
                    1644,
                    rt.oid as i64,
                    fk.deferrable,
                    fk.initially_deferred,
                );
                emit(
                    &mut rows,
                    &mut next_oid,
                    &mut ri_oid_of,
                    t.oid as i64,
                    tname,
                    'c',
                    17,
                    1645,
                    rt.oid as i64,
                    fk.deferrable,
                    fk.initially_deferred,
                );
                // Parent side on each referenced table/leaf.
                // v2.48: only the LOCAL (root) FK row owns the
                // action triggers — PG19 creates them once per
                // constraint, not per FK-side partition clone
                // (foreign_key.sql expects 2, not 2 per clone).
                for (pname, poid) in &parent_tables {
                    if !fk.is_local {
                        break;
                    }
                    let _ = pname;
                    // v2.72: PG19 createForeignKeyActionTriggers —
                    // only a NO ACTION action trigger inherits the
                    // constraint's deferrability; RESTRICT / CASCADE /
                    // SET NULL / SET DEFAULT action triggers are
                    // created deferrable=false, initdeferred=false.
                    let (del_def, del_init) = if fk.on_delete_no_action {
                        (fk.deferrable, fk.initially_deferred)
                    } else {
                        (false, false)
                    };
                    let (upd_def, upd_init) = if fk.on_update_no_action {
                        (fk.deferrable, fk.initially_deferred)
                    } else {
                        (false, false)
                    };
                    emit(
                        &mut rows,
                        &mut next_oid,
                        &mut ri_oid_of,
                        *poid,
                        pname,
                        'a',
                        9,
                        ri_fnoid(fk.on_delete, false, fk.on_delete_no_action),
                        t.oid as i64,
                        del_def,
                        del_init,
                    );
                    emit(
                        &mut rows,
                        &mut next_oid,
                        &mut ri_oid_of,
                        *poid,
                        pname,
                        'a',
                        17,
                        ri_fnoid(fk.on_update, true, fk.on_update_no_action),
                        t.oid as i64,
                        upd_def,
                        upd_init,
                    );
                }
            }
        }
    }
    (schema, rows)
}

/// v2.15: pg_get_constraintdef(oid) — render one constraint's
/// definition from the virtual pg_constraint rows (PG19 ruleutils.c
/// get_constraintdef). Unknown OID yields None (PG returns NULL).
/// The engine conflates NO ACTION with RESTRICT in FkAction, so a
/// Restrict action renders as nothing (PG prints nothing for the
/// far more common unspecified NO ACTION).
pub(crate) fn pg_constraintdef_for_oid(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
    oid: i64,
) -> Option<String> {
    let (_, rows) = pg_constraint_scan(db, snap, own, session);
    let mut hit: Option<(String, u8, i64)> = None;
    for r in &rows {
        if let (Value::Int(o), Value::Text(cn), Value::SingleChar(ct), Value::Int(relid)) =
            (&r.cells[0], &r.cells[1], &r.cells[3], &r.cells[8])
        {
            if *o == oid {
                hit = Some((cn.to_string(), *ct, *relid));
                break;
            }
        }
    }
    let (cname, contype, relid) = hit?;
    // Find the owning table by OID.
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    if let Some(tmps) = db.temp_tables.get(&session) {
        let mut tn: Vec<&String> = tmps.keys().collect();
        tn.sort();
        names.extend(tn);
    }
    let t = names.iter().find_map(|n| {
        db.find_table(n, snap, &[own], session)
            .filter(|t| t.oid as i64 == relid)
    })?;
    let action_str = |a: crate::sql::FkAction, cols: &Option<Vec<String>>| -> String {
        use crate::sql::FkAction::*;
        let base = match a {
            Restrict => return String::new(),
            Cascade => "CASCADE".to_string(),
            SetNull => "SET NULL".to_string(),
            SetDefault => "SET DEFAULT".to_string(),
        };
        match cols {
            Some(cs) => format!("{} ({})", base, cs.join(", ")),
            None => base,
        }
    };
    match contype {
        b'x' => {
            // v2.44: EXCLUDE USING <method> (<elem> WITH <op>, ...)
            // [WHERE (<pred>)] (PG19 ruleutils.c
            // pg_get_constraintdef_worker CONSTR_EXCLUSION; INCLUDE
            // columns are not part of the constraint definition
            // text).
            let x = t.excls.iter().find(|x| x.name == cname)?;
            let elems: Vec<String> = x
                .elems
                .iter()
                .map(|e| {
                    format!(
                        "{} WITH {}",
                        crate::exec::indexes::excl_elem_label(t, e),
                        e.op
                    )
                })
                .collect();
            let pred = match &x.predicate {
                // deparse_filter already parenthesizes.
                Some(p) => format!(" WHERE {}", crate::exec::publication::deparse_filter(p)),
                None => String::new(),
            };
            Some(format!(
                "EXCLUDE USING {} ({}){}",
                x.method,
                elems.join(", "),
                pred
            ))
        }
        b'p' => {
            let pk = t.pkey.as_ref().filter(|p| p.name == cname)?;
            // v2.29: INCLUDE columns render after the key list.
            let inc = if pk.include.is_empty() {
                String::new()
            } else {
                format!(" INCLUDE ({})", pk.include.join(", "))
            };
            if pk.without_overlaps {
                return Some(format!(
                    "PRIMARY KEY ({} WITHOUT OVERLAPS){}",
                    pk.cols.join(", "),
                    inc
                ));
            }
            Some(format!("PRIMARY KEY ({}){}", pk.cols.join(", "), inc))
        }
        b'u' => {
            let u = t.uniques.iter().find(|u| u.name == cname)?;
            let nnd = if u.nulls_not_distinct {
                " NULLS NOT DISTINCT"
            } else {
                ""
            };
            let inc = if u.include.is_empty() {
                String::new()
            } else {
                format!(" INCLUDE ({})", u.include.join(", "))
            };
            if u.without_overlaps {
                return Some(format!(
                    "UNIQUE{} ({} WITHOUT OVERLAPS){}",
                    nnd,
                    u.cols.join(", "),
                    inc
                ));
            }
            Some(format!("UNIQUE{} ({}){}", nnd, u.cols.join(", "), inc))
        }
        b'c' => {
            let c = t
                .checks
                .iter()
                .find(|c| c.name == cname && c.kind == crate::sql::CheckKind::Check)?;
            Some(format!(
                "CHECK ({})",
                crate::exec::publication::deparse_filter(&c.expr)
            ))
        }
        b'n' => Some("NOT NULL".to_string()),
        b'f' => {
            let f = t.fks.iter().find(|f| f.name == cname)?;
            let parent_pk = if f.ref_cols.is_empty() {
                db.find_table(&f.ref_table, snap, &[own], session)
                    .and_then(|pt| pt.pkey.clone())
            } else {
                None
            };
            // v2.31: an omitted referenced list on a PERIOD foreign
            // key resolves the PERIOD column from the WITHOUT
            // OVERLAPS primary key (PG renders it explicitly).
            let eff_ref_period: Option<String> = f.ref_period_col.clone().or_else(|| {
                if f.ref_cols.is_empty() && f.period_col.is_some() {
                    parent_pk
                        .as_ref()
                        .filter(|pk| pk.without_overlaps)
                        .and_then(|pk| pk.cols.last().cloned())
                } else {
                    None
                }
            });
            let ref_cols = if f.ref_cols.is_empty() {
                match &parent_pk {
                    Some(pk) => {
                        if eff_ref_period.is_some() && f.ref_period_col.is_none() {
                            pk.cols[..pk.cols.len().saturating_sub(1)].to_vec()
                        } else {
                            pk.cols.clone()
                        }
                    }
                    None => Vec::new(),
                }
            } else {
                f.ref_cols.clone()
            };
            // v2.31: PERIOD rendering (ruleutils.c decompile):
            // the PERIOD column rides last, prefixed, on both sides.
            let child_list = match &f.period_col {
                Some(pc) => format!("{}, PERIOD {}", f.cols.join(", "), pc),
                None => f.cols.join(", "),
            };
            let ref_list = match &eff_ref_period {
                Some(rpc) => {
                    let scalar: Vec<&String> = ref_cols.iter().filter(|c| *c != rpc).collect();
                    if scalar.len() == ref_cols.len() {
                        format!("{}, PERIOD {}", ref_cols.join(", "), rpc)
                    } else {
                        format!(
                            "{}, PERIOD {}",
                            scalar
                                .iter()
                                .map(|c| c.as_str())
                                .collect::<Vec<_>>()
                                .join(", "),
                            rpc
                        )
                    }
                }
                None => ref_cols.join(", "),
            };
            let mut s = format!(
                "FOREIGN KEY ({}) REFERENCES {}({})",
                child_list, f.ref_table, ref_list
            );
            if f.match_full {
                s.push_str(" MATCH FULL");
            }
            let del = action_str(f.on_delete, &f.on_delete_cols);
            if !del.is_empty() {
                s.push_str(&format!(" ON DELETE {}", del));
            }
            let upd = action_str(f.on_update, &f.on_update_cols);
            if !upd.is_empty() {
                s.push_str(&format!(" ON UPDATE {}", upd));
            }
            Some(s)
        }
        _ => None,
    }
}

/// v2.09: render a CREATE TRIGGER definition for one stored trigger
/// (pg_get_triggerdef's core; the pretty variant is not rendered
/// differently in this engine).
pub(crate) fn trigger_def_text(tname: &str, tr: &crate::sql::TriggerDef) -> String {
    let timing = match tr.timing {
        crate::sql::TriggerTiming::Before => "BEFORE",
        crate::sql::TriggerTiming::After => "AFTER",
        crate::sql::TriggerTiming::InsteadOf => "INSTEAD OF",
    };
    let mut events: Vec<&str> = Vec::new();
    if (tr.events & crate::sql::trig_event::INSERT) != 0 {
        events.push("INSERT");
    }
    if (tr.events & crate::sql::trig_event::DELETE) != 0 {
        events.push("DELETE");
    }
    if (tr.events & crate::sql::trig_event::UPDATE) != 0 {
        if tr.update_cols.is_empty() {
            events.push("UPDATE");
        } else {
            events.push("UPDATE");
        }
    }
    if (tr.events & crate::sql::trig_event::TRUNCATE) != 0 {
        events.push("TRUNCATE");
    }
    let ev = if !tr.update_cols.is_empty()
        && (tr.events & crate::sql::trig_event::UPDATE) != 0
        && tr.events == crate::sql::trig_event::UPDATE
    {
        format!("UPDATE OF {}", tr.update_cols.join(", "))
    } else {
        events.join(" OR ")
    };
    let constraint = if tr.is_constraint { "CONSTRAINT " } else { "" };
    let level = if tr.for_each_row { "ROW" } else { "STATEMENT" };
    // v2.14: REFERENCING clause (PG19 ruleutils order: after the
    // relation name, before FOR EACH).
    let mut referencing = String::new();
    if let Some(n) = &tr.old_table {
        referencing.push_str(&format!(" REFERENCING OLD TABLE AS {}", n));
    }
    if let Some(n) = &tr.new_table {
        referencing.push_str(&format!(" REFERENCING NEW TABLE AS {}", n));
    }
    // v2.14: WHEN clause (bounded deparse — the comparison shapes
    // the suites use) and the EXECUTE argument list.
    let when = match &tr.when_expr {
        Some(e) => format!(" WHEN ({})", deparse_when_expr(e)),
        None => String::new(),
    };
    let args: Vec<String> = tr
        .args
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "''")))
        .collect();
    format!(
        "CREATE {}{}TRIGGER {} {} {} ON {}{} FOR EACH {}{} EXECUTE FUNCTION {}({})",
        constraint,
        "",
        tr.name,
        timing,
        ev,
        tname,
        referencing,
        level,
        when,
        tr.function,
        args.join(", ")
    )
}

/// v2.14: bounded SQL deparse of a trigger WHEN expression for
/// pg_get_triggerdef (comparison / IS DISTINCT FROM / boolean
/// shapes over OLD./NEW. columns — the forms the regression suites
/// exercise). Unknown shapes fall back to a neutral `true` rather
/// than failing the catalog read.
pub(crate) fn deparse_when_expr(e: &crate::sql::Expr) -> String {
    use crate::sql::{CmpOp, Expr, Literal};
    fn col(q: &Option<String>, n: &str) -> String {
        match q {
            Some(t) => format!("{}.{}", t.to_lowercase(), n),
            None => n.to_string(),
        }
    }
    match e {
        Expr::Column { table, name } => col(table, name),
        Expr::WholeRow { qual } => format!("{}.*", qual.to_lowercase()),
        Expr::Literal(Literal::Int(i)) => i.to_string(),
        Expr::Literal(Literal::Text(t)) => format!("'{}'", t.replace('\'', "''")),
        Expr::Literal(Literal::Bool(b)) => if *b { "true" } else { "false" }.to_string(),
        Expr::Cmp { op, left, right } => {
            let o = match op {
                CmpOp::Eq => "=",
                CmpOp::Ne => "<>",
                CmpOp::Lt => "<",
                CmpOp::Le => "<=",
                CmpOp::Gt => ">",
                CmpOp::Ge => ">=",
                CmpOp::ImageEq => "=",
            };
            format!(
                "{} {} {}",
                deparse_when_expr(left),
                o,
                deparse_when_expr(right)
            )
        }
        Expr::IsDistinctFrom { left, right, neg } => format!(
            "{} IS {}DISTINCT FROM {}",
            deparse_when_expr(left),
            if *neg { "NOT " } else { "" },
            deparse_when_expr(right)
        ),
        Expr::And(l, r) => format!("{} AND {}", deparse_when_expr(l), deparse_when_expr(r)),
        Expr::Or(l, r) => format!("{} OR {}", deparse_when_expr(l), deparse_when_expr(r)),
        Expr::Not(x) => format!("NOT {}", deparse_when_expr(x)),
        Expr::IsNull { expr, neg } => format!(
            "{} IS {}NULL",
            deparse_when_expr(expr),
            if *neg { "NOT " } else { "" }
        ),
        _ => "true".to_string(),
    }
}

/// v2.09: pg_get_triggerdef's lookup — the rendered definition for
/// the synthetic pg_trigger OID, or None when no such row exists.
pub(crate) fn pg_triggerdef_for_oid(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
    oid: i64,
) -> Option<String> {
    let src = collect_trigger_rows(db, snap, own, session);
    src.iter()
        .enumerate()
        .find_map(|(i, (tname, _t, tr, _parent))| {
            if 30000 + i as i64 == oid {
                Some(trigger_def_text(tname, tr))
            } else {
                None
            }
        })
}
