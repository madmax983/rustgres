// v1.78 mechanical split: moved verbatim from src/exec.rs (51338-53163).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// Result-column typing (Describe + execution agree via describe_select)
// ---------------------------------------------------------------------------

/// Working schemas of the FROM clause: one entry per source, in order.
/// Unknown tables are an error here (42P01); parameter inference uses
/// `unwrap_or_default` instead, so a bad table doesn't break Bind.
pub(crate) fn from_schemas(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    from: &[FromItem],
    visible: &[CteDef],
    bindings: &[Rc<CteBinding>],
    // v0.99: enclosing query's schemas, for correlated references inside
    // derived tables (PG19: a FROM-subquery sees enclosing ranges, but
    // not same-level FROM siblings).
    outer_schemas: &[&[QCol]],
    // v1.10: schemas of textually-preceding FROM items (cross-nest
    // LATERAL, PG19). Only LATERAL items may see the prefix.
    prefix_schemas: &[&[QCol]],
) -> Result<Vec<Vec<QCol>>, ExecError> {
    let mut out = Vec::new();
    for item in from {
        from_schema_item(
            eng,
            snap,
            own,
            session,
            item,
            &mut out,
            visible,
            bindings,
            outer_schemas,
            prefix_schemas,
        )?;
    }
    Ok(out)
}

pub(crate) fn from_schema_item(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    item: &FromItem,
    out: &mut Vec<Vec<QCol>>,
    visible: &[CteDef],
    bindings: &[Rc<CteBinding>],
    outer_schemas: &[&[QCol]],
    // v1.10: schemas of textually-preceding FROM items (cross-nest
    // LATERAL, PG19). Only LATERAL items may see the prefix.
    prefix_schemas: &[&[QCol]],
) -> Result<(), ExecError> {
    match item {
        FromItem::Table {
            name,
            alias,
            col_aliases,
            ..
        } => {
            // v2.55: pg_catalog.-qualified references describe
            // against the bare catalog name (mirrors build_source).
            let bare_owned: String;
            let name: &String = match name.strip_prefix("pg_catalog.") {
                Some(rest) => {
                    bare_owned = rest.to_string();
                    &bare_owned
                }
                None => name,
            };
            // v0.23: `FROM tbl [AS] x (a, b, c)` — positional column
            // renames, applied on every describe sub-path (the executor
            // already applies them; the describe path ignored them).
            // More aliases than columns is 42601, like PostgreSQL.
            // `qual` is defined before each use below.
            let apply_aliases = |schema: Vec<QCol>| -> Result<Vec<QCol>, ExecError> {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                apply_col_aliases(schema, &qual, col_aliases)
            };
            // v0.10: materialized CTE bindings (e.g. the recursive CTE
            // currently being evaluated) shadow everything.
            if let Some(b) = bindings.iter().rev().find(|b| b.name == *name) {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                out.push(apply_aliases(
                    b.schema
                        .iter()
                        .map(|c| QCol {
                            qual: qual.clone(),
                            name: c.name.clone(),
                            ty: c.ty.clone(),

                            hidden: false,
                            src_ord: c.src_ord,
                        })
                        .collect(),
                )?);
                return Ok(());
            }
            // v0.10: CTEs shadow everything (like Postgres). `visible`
            // holds outer scopes' CTEs plus this query's own WITH list;
            // only CTEs before this one (outer + earlier siblings) are
            // visible to its body — a CTE never sees itself or later
            // siblings.
            if let Some(pos) = visible.iter().rposition(|c| c.name == *name) {
                let schema = describe_cte(
                    eng,
                    snap,
                    own,
                    session,
                    &visible[pos],
                    &visible[..pos],
                    outer_schemas,
                )?;
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                out.push(
                    schema
                        .into_iter()
                        .map(|mut c| {
                            c.qual = qual.clone();
                            c
                        })
                        .collect(),
                );
                return Ok(());
            }
            // v0.9: information_schema virtual tables.
            if name == "information_schema.tables" {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = info_tables_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.13: pg_replication_slots is virtual too.
            if name.as_str() == "pg_replication_slots"
                && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_replication_slots_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            if name == "information_schema.columns" {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = info_columns_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            if name == "information_schema.column_column_usage" {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = info_column_column_usage_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.18: information_schema.views.
            if name == "information_schema.views" {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = info_views_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.14: information_schema.triggers.
            if name == "information_schema.triggers" {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = info_triggers_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.98: information_schema.sequences.
            if name == "information_schema.sequences" {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = info_sequences_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.36: information_schema foreign-data views.
            if is_foreign_info_view(name) {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = info_foreign_schema(name)
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v1.96: information_schema privilege views.
            let priv_view_schema = match name.as_str() {
                "information_schema.table_privileges" => Some(info_table_privileges_schema()),
                "information_schema.role_table_grants" => {
                    Some(info_table_privileges_scan_schema_rtg())
                }
                "information_schema.column_privileges" => Some(info_column_privileges_schema()),
                "information_schema.enabled_roles" => Some(info_enabled_roles_schema()),
                "information_schema.applicable_roles" => Some(info_applicable_roles_schema()),
                _ => None,
            };
            if let Some(s0) = priv_view_schema {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = s0
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.9: views describe as their stored SELECT's schema.
            if let Some(view) = eng.db.find_view(name, snap, own) {
                // v2.65: restrict_nonsystem_relation_kind = 'view'
                // blocks the expansion (55000), as in build_source.
                crate::exec::views::check_view_access_restricted(name)?;
                let stmt = eng.cached_view_parse(&view.query).map_err(sql_err)?;
                let select = match stmt {
                    Stmt::Select(s) => s,
                    _ => {
                        return Err(exec_err(
                            "0A000",
                            format!("view \"{}\" query is not a SELECT", name),
                        ));
                    }
                };
                let cols = describe_select(eng, snap, own, session, &select, &[], &[])?;
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = cols
                    .into_iter()
                    .enumerate()
                    .map(|(i, (cn, ty))| QCol {
                        qual: qual.clone(),
                        name: view.col_aliases.get(i).cloned().unwrap_or(cn),
                        ty,

                        hidden: false,
                        src_ord: i as u32,
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.8: the pg_stats system catalog is virtual — a real table
            // by that name takes precedence.
            if virt_catalog_name(&name) == "pg_stats"
                && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_stats_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.17: extended-statistics catalogs are virtual.
            // v2.33: pg_statistic joins the family; pg_catalog.
            // qualifiers are accepted.
            if matches!(
                virt_catalog_name(&name),
                "pg_statistic"
                    | "pg_statistic_ext"
                    | "pg_statistic_ext_data"
                    | "pg_stats_ext"
                    | "pg_stats_ext_exprs"
            ) && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let base_schema = match virt_catalog_name(&name) {
                    "pg_statistic" => pg_statistic_schema(),
                    "pg_statistic_ext" => pg_statistic_ext_schema(),
                    "pg_statistic_ext_data" => pg_statistic_ext_data_schema(),
                    "pg_stats_ext" => pg_stats_ext_schema(),
                    _ => pg_stats_ext_exprs_schema(),
                };
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = base_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.34: the pg_stat_* monitoring views + pg_settings
            // are virtual (pgstat.rs).
            if is_pgstat_view(virt_catalog_name(&name))
                && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pgstat_schema(virt_catalog_name(&name))
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.36: the foreign-data catalogs are virtual.
            if matches!(
                virt_catalog_name(&name),
                "pg_foreign_data_wrapper"
                    | "pg_foreign_server"
                    | "pg_foreign_table"
                    | "pg_user_mapping"
                    | "pg_user_mappings"
            ) && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let base_schema = match virt_catalog_name(&name) {
                    "pg_foreign_data_wrapper" => pg_foreign_data_wrapper_schema(),
                    "pg_foreign_server" => pg_foreign_server_schema(),
                    "pg_foreign_table" => pg_foreign_table_schema(),
                    "pg_user_mapping" => pg_user_mapping_schema(),
                    _ => pg_user_mappings_schema(),
                };
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = base_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.37: pg_class is virtual too (TOAST introspection).
            if name == "pg_class" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_class_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.67: pg_locks is virtual too (locks.rs).
            if name == "pg_locks" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_locks_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.06: pg_constraint is virtual too (bounded catalog subset).
            if name == "pg_constraint" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_constraint_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.65: pg_views is virtual (see join.rs build_source).
            if name == "pg_views" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_views_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.19: pg_rewrite / pg_rules are virtual too.
            if matches!(name.as_str(), "pg_rewrite" | "pg_rules")
                && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let base_schema = match name.as_str() {
                    "pg_rewrite" => pg_rewrite_schema(),
                    _ => pg_rules_schema(),
                };
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = base_schema
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.09: pg_trigger is virtual too (bounded catalog subset).
            if name == "pg_trigger" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_trigger_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.88: pg_attribute is virtual too (bounded catalog subset).
            if name == "pg_attribute" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_attribute_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.96: pg_inherits is virtual too (inheritance catalog).
            if name == "pg_inherits" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_inherits_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.29: pg_index / pg_indexes are virtual too.
            if matches!(name.as_str(), "pg_index" | "pg_indexes")
                && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = (if name == "pg_index" {
                    pg_index_schema()
                } else {
                    pg_indexes_schema()
                })
                .into_iter()
                .map(|mut c| {
                    c.qual = qual.clone();
                    c
                })
                .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.98: pg_sequences is virtual too (sequence catalog).
            if name == "pg_sequences" && eng.db.find_table(name, snap, &[own], session).is_none() {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = pg_sequences_schema()
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v2.04: publication catalog views are virtual too.
            if matches!(
                name.as_str(),
                "pg_publication"
                    | "pg_publication_rel"
                    | "pg_publication_namespace"
                    | "pg_publication_tables"
                    | "pg_publication_sequences"
            ) && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let raw = match name.as_str() {
                    "pg_publication" => pg_publication_schema(),
                    "pg_publication_rel" => pg_publication_rel_schema(),
                    "pg_publication_namespace" => pg_publication_namespace_schema(),
                    "pg_publication_tables" => pg_publication_tables_schema(),
                    _ => pg_publication_sequences_schema(),
                };
                let schema: Vec<QCol> = raw
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v1.95: pg_policies / pg_policy are virtual too.
            if matches!(name.as_str(), "pg_policies" | "pg_policy")
                && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let raw = if name == "pg_policies" {
                    pg_policies_schema()
                } else {
                    pg_policy_schema()
                };
                let schema: Vec<QCol> = raw
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v1.96: large-object + namespace + default-ACL +
            // dependency virtual catalogs.
            if matches!(
                name.as_str(),
                "pg_largeobject"
                    | "pg_largeobject_metadata"
                    | "pg_namespace"
                    | "pg_default_acl"
                    | "pg_shdepend"
                    | "pg_depend"
                    | "pg_aios"
                    | "pg_backend_memory_contexts"
                    | "pg_shmem_allocations"
                    | "pg_stat_activity"
                    | "pg_database"
                    | "pg_collation"
                    | "pg_enum"
                    | "pg_type"
                    | "pg_aggregate"
                    | "pg_ts_dict"
                    | "pg_ts_config"
                    | "pg_ts_config_map"
                    | "pg_ts_parser"
                    | "pg_ts_template"
            ) && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let (raw, _) = match name.as_str() {
                    "pg_largeobject" | "pg_largeobject_metadata" => {
                        pg_largeobject_scan(&eng.db, &name)
                    }
                    "pg_database" => (pg_database_schema(), Vec::new()),
                    "pg_collation" => (pg_collation_schema(), Vec::new()),
                    "pg_ts_dict" | "pg_ts_config" | "pg_ts_config_map" | "pg_ts_parser"
                    | "pg_ts_template" => (pg_ts_scan(&eng.db, &name).0, Vec::new()),
                    "pg_aggregate" => (pg_aggregate_schema(), Vec::new()),
                    "pg_enum" => (pg_enum_schema(), Vec::new()),
                    "pg_type" => (pg_type_schema(), Vec::new()),
                    "pg_namespace" => pg_namespace_scan(&eng.db),
                    "pg_default_acl" => pg_default_acl_scan(&eng.db),
                    "pg_shdepend" => pg_shdepend_scan(&eng.db, snap, own, session),
                    "pg_depend" => pg_depend_scan(&eng.db, snap, own, session),
                    "pg_stat_activity" => (pg_stat_activity_schema(), Vec::new()),
                    _ => pg_empty_stub_scan(&name),
                };
                let schema: Vec<QCol> = raw
                    .into_iter()
                    .map(|mut c| {
                        c.qual = qual.clone();
                        c
                    })
                    .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            // v0.11: the role catalogs are virtual too.
            if matches!(
                name.as_str(),
                "pg_authid" | "pg_roles" | "pg_user" | "pg_auth_members"
            ) && eng.db.find_table(name, snap, &[own], session).is_none()
            {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                let schema: Vec<QCol> = match name.as_str() {
                    "pg_roles" => pg_roles_schema(),
                    "pg_user" => pg_user_schema(),
                    "pg_auth_members" => pg_auth_members_schema(),
                    _ => pg_authid_schema(),
                }
                .into_iter()
                .map(|mut c| {
                    c.qual = qual.clone();
                    c
                })
                .collect();
                out.push(apply_aliases(schema)?);
                return Ok(());
            }
            let t = eng
                .db
                .find_table(name, snap, &[own], session)
                .ok_or_else(|| {
                    exec_err("42P01", format!("relation \"{}\" does not exist", name))
                })?;
            let qual = alias.clone().unwrap_or_else(|| name.clone());
            // v0.23: positional renames apply to plain tables too.
            let schema: Vec<QCol> = t
                .columns
                .iter()
                .enumerate()
                .map(|(i, (n, ty))| QCol {
                    qual: qual.clone(),
                    name: n.clone(),
                    ty: *ty,
                    hidden: false,
                    // v0.23: source ordinal for `qual.*` ordering.
                    src_ord: i as u32,
                })
                .collect();
            out.push(apply_aliases(schema)?);
            Ok(())
        }
        FromItem::Derived {
            sub,
            alias,
            col_aliases,
            ..
        } => {
            // v0.99: a FROM-subquery's correlated references resolve
            // against the enclosing query's schemas (PG19); same-level
            // FROM siblings stay invisible (they are not in
            // `outer_schemas`).
            // v2.35: thread the materialized CTE bindings through —
            // at execution time a set-op branch is described on its
            // own (describe_select with the carrier's bindings), so
            // dropping them here lost every enclosing CTE reference
            // inside a derived table (42P01 "relation aset does not
            // exist" for WITH ... SELECT ... FROM (SELECT ... FROM
            // aset) ... UNION ALL ...).
            let cols = describe_select_outer(
                eng,
                snap,
                own,
                session,
                sub,
                visible,
                bindings,
                outer_schemas,
            )?;
            // v0.23: more column aliases than output columns is 42601.
            check_col_alias_arity(alias, cols.len(), col_aliases)?;
            out.push(
                cols.into_iter()
                    .enumerate()
                    .map(|(i, (n, ty))| QCol {
                        qual: alias.clone(),
                        // v0.23: `(SELECT ...) AS s(x, y)` positional renames.
                        name: col_aliases.get(i).cloned().unwrap_or(n),
                        ty,

                        hidden: false,
                        src_ord: i as u32,
                    })
                    .collect(),
            );
            Ok(())
        }
        // v0.32: table functions describe as their output columns (all
        // text); unknown functions are 42883. v0.43: pg_input_error_info
        // describes as PG's four OUT columns. v0.46: shared
        // table_function_col_names (adds generate_series); the schema is
        // statically inferred from the argument types (same helper as
        // the executor), so wire OIDs match execution. Prior FROM items
        // (`out`) are visible to the arguments, as in the executor.
        FromItem::Function {
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            ..
        } if crate::exec::join::is_from_expr_function(name) => {
            let cols = crate::exec::join::from_expr_function_schema(
                eng,
                snap,
                own,
                session,
                name,
                args,
                alias,
                col_aliases,
                col_defs,
            )?;
            out.push(cols);
            Ok(())
        }
        FromItem::Function {
            name,
            args,
            alias,
            col_aliases,
            col_defs,
            json_table,
            xml_table,
            ordinality,
            rows_from,
            ..
        } => {
            let left: Vec<QCol> = out.iter().flatten().cloned().collect();
            let cols = lateral_function_schema(
                eng,
                snap,
                own,
                session,
                name,
                args,
                alias,
                col_aliases,
                col_defs,
                json_table.as_deref(),
                xml_table.as_deref(),
                &left,
                *ordinality,
                rows_from,
            )?;
            out.push(cols);
            Ok(())
        }
        // v0.14: VALUES columns are `column1`, ... typed from the first
        // row's expressions (all-NULL columns describe as TEXT).
        // v0.21: explicit `AS t(a, b)` column aliases override the names.
        // v0.21: pick the highest type across all rows (float8 wins over
        // numeric), like PG's VALUES type coercion.
        FromItem::Values {
            rows,
            alias,
            col_aliases,
            ..
        } => {
            let ncols = rows.first().map(|r| r.len()).unwrap_or(0);
            // v0.23: more column aliases than VALUES columns is 42601.
            check_col_alias_arity(alias, ncols, col_aliases)?;
            out.push(
                (0..ncols)
                    .map(|i| {
                        let ty = rows
                            .iter()
                            .filter_map(|r| r.get(i))
                            .filter_map(|e| hint_type(eng, snap, own, session, &[], e))
                            .max_by_key(|t| type_rank(t))
                            .unwrap_or(ColType::Text);
                        QCol {
                            qual: alias.clone(),
                            name: col_aliases
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| format!("column{}", i + 1)),
                            ty,

                            hidden: false,
                            src_ord: i as u32,
                        }
                    })
                    .collect(),
            );
            Ok(())
        }
        FromItem::Join {
            left,
            right,
            kind,
            using,
            natural,
            using_alias,
            alias,
            col_aliases,
            ..
        } => {
            // v0.23: a join contributes a single merged schema (same layout
            // as the executor builds), not two side-by-side schemas.
            let mut l: Vec<Vec<QCol>> = Vec::new();
            from_schema_item(
                eng,
                snap,
                own,
                session,
                left,
                &mut l,
                visible,
                bindings,
                outer_schemas,
                prefix_schemas,
            )?;
            let lflat: Vec<QCol> = l.into_iter().flatten().collect();
            // v1.10: LATERAL (explicit `LATERAL (SELECT ...)` /
            // `LATERAL (VALUES ...)` / `LATERAL func(...)`, plus the
            // v0.46 implicit-LATERAL comma case): the right schema comes
            // from the same static helper the executor uses, with the
            // left schema as the innermost enclosing scope — so Describe
            // and execution agree exactly.
            let is_comma = matches!(kind, JoinKind::Cross)
                && using.is_empty()
                && !natural
                && using_alias.is_none()
                && alias.is_none();
            let lateral_right: Option<LateralRight> = match right.as_ref() {
                FromItem::Function {
                    name,
                    args,
                    alias: falias,
                    col_aliases: fca,
                    col_defs,
                    lateral,
                    json_table,
                    xml_table,
                    ordinality,
                    rows_from,
                } if *lateral
                    || (is_comma
                        && (function_args_lateral(args, &lflat)
                            || rows_from
                                .iter()
                                .any(|part| function_args_lateral(&part.args, &lflat)))) =>
                {
                    Some(LateralRight::Func {
                        name: name.as_str(),
                        args: args.as_slice(),
                        alias: falias,
                        col_aliases: fca.as_slice(),
                        col_defs: col_defs.as_slice(),
                        json_table: json_table.as_deref(),
                        xml_table: xml_table.as_deref(),
                        ordinality: *ordinality,
                        rows_from: rows_from.as_slice(),
                    })
                }
                FromItem::Derived {
                    sub,
                    alias,
                    col_aliases,
                    lateral: true,
                } => Some(LateralRight::Derived {
                    sub,
                    alias: alias.as_str(),
                    col_aliases: col_aliases.as_slice(),
                }),
                FromItem::Values {
                    rows,
                    alias,
                    col_aliases,
                    lateral: true,
                } => Some(LateralRight::Values {
                    rows: rows.as_slice(),
                    alias: alias.as_str(),
                    col_aliases: col_aliases.as_slice(),
                }),
                _ => None,
            };
            // v1.10: PG19 forbids a CORRELATED lateral reference on
            // RIGHT/FULL joins (same rule as the executor, so EXPLAIN
            // agrees).
            if let Some(lr) = &lateral_right {
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    let mut scope_schemas: Vec<&[QCol]> =
                        Vec::with_capacity(prefix_schemas.len() + 1);
                    scope_schemas.extend_from_slice(prefix_schemas);
                    scope_schemas.push(&lflat);
                    if lateral_is_correlated(
                        eng,
                        snap,
                        own,
                        session,
                        bindings,
                        outer_schemas,
                        &scope_schemas,
                        lr,
                    ) {
                        return Err(exec_err(
                            "42P10",
                            "invalid reference to FROM-clause entry: \
                             the combining JOIN type must be INNER or LEFT \
                             for a LATERAL reference",
                        ));
                    }
                }
            }
            let rflat: Vec<QCol> = match &lateral_right {
                Some(lr) => {
                    // v1.10: cross-nest LATERAL sees the prefix schemas
                    // between the outer query and the immediate left.
                    let mut scope_schemas: Vec<&[QCol]> =
                        Vec::with_capacity(prefix_schemas.len() + 1);
                    scope_schemas.extend_from_slice(prefix_schemas);
                    scope_schemas.push(&lflat);
                    lateral_right_schema(
                        eng,
                        snap,
                        own,
                        session,
                        bindings,
                        outer_schemas,
                        &scope_schemas,
                        lr,
                    )?
                }
                None => {
                    let mut r: Vec<Vec<QCol>> = Vec::new();
                    // v1.10: a right subtree containing a lateral item
                    // sees the left schema as preceding-sibling scope
                    // (cross-nest); a non-lateral right keeps the
                    // original prefix (siblings stay invisible).
                    let right_prefix: Vec<&[QCol]> = if from_item_has_lateral(right) {
                        let mut p: Vec<&[QCol]> = Vec::with_capacity(prefix_schemas.len() + 1);
                        p.extend_from_slice(prefix_schemas);
                        p.push(&lflat);
                        p
                    } else {
                        prefix_schemas.to_vec()
                    };
                    from_schema_item(
                        eng,
                        snap,
                        own,
                        session,
                        right,
                        &mut r,
                        visible,
                        bindings,
                        outer_schemas,
                        &right_prefix,
                    )?;
                    r.into_iter().flatten().collect()
                }
            };
            let layout = plan_join(
                &lflat,
                &rflat,
                using,
                *natural,
                using_alias.as_deref(),
                alias.as_deref(),
                col_aliases,
            )?;
            out.push(layout.schema);
            Ok(())
        }
    }
}

/// v0.10: output schema of one CTE for the Describe path. `earlier` holds
/// the CTEs visible to the body (outer scopes + earlier siblings — never
/// the CTE itself). A recursive CTE describes as its non-recursive term.
/// v1.39: describe the RETURNING columns of a data-modifying CTE body,
/// mirroring `describe_columns`' DML arms. An empty RETURNING list means
/// zero columns.
pub(crate) fn describe_cte_dml(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    stmt: &Stmt,
) -> Result<Vec<(String, ColType)>, ExecError> {
    match stmt {
        Stmt::Insert {
            table,
            alias,
            returning,
            ..
        } => {
            if returning.is_empty() {
                Ok(Vec::new())
            } else {
                // v2.43: an INSERT target alias hides the table
                // name in RETURNING (PG19), like UPDATE/DELETE.
                Ok(describe_returning(
                    eng,
                    snap,
                    own,
                    session,
                    table,
                    alias.as_deref().unwrap_or(table),
                    &[],
                    returning,
                    false,
                )?
                .0)
            }
        }
        Stmt::Update {
            table,
            alias,
            from,
            returning,
            with,
            ..
        } => {
            if returning.is_empty() {
                Ok(Vec::new())
            } else {
                let extra = from_schemas(eng, snap, own, session, from, with, &[], &[], &[])?;
                Ok(describe_returning(
                    eng,
                    snap,
                    own,
                    session,
                    table,
                    alias.as_deref().unwrap_or(table),
                    &extra,
                    returning,
                    true,
                )?
                .0)
            }
        }
        Stmt::Delete {
            table,
            alias,
            using,
            returning,
            with,
            ..
        } => {
            if returning.is_empty() {
                Ok(Vec::new())
            } else {
                let extra = from_schemas(eng, snap, own, session, using, with, &[], &[], &[])?;
                Ok(describe_returning(
                    eng,
                    snap,
                    own,
                    session,
                    table,
                    alias.as_deref().unwrap_or(table),
                    &extra,
                    returning,
                    true,
                )?
                .0)
            }
        }
        Stmt::Merge {
            table,
            alias,
            source,
            returning,
            with,
            ..
        } => {
            if returning.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(describe_merge_returning(
                    eng,
                    snap,
                    own,
                    session,
                    table,
                    alias.as_deref(),
                    source,
                    with,
                    returning,
                )?
                .0)
            }
        }
        _ => Err(exec_err(
            "0A000",
            "data-modifying CTE body must be INSERT, UPDATE, or DELETE",
        )),
    }
}

pub(crate) fn describe_cte(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    cte: &CteDef,
    earlier: &[CteDef],
    // v2.64: schemas of the enclosing query levels visible at the
    // reference site — a CTE body may hold correlated references when
    // its defining level sits inside a LATERAL / correlated subquery
    // (mirrors the executor's materialize_ctes outer threading).
    outer_schemas: &[&[QCol]],
) -> Result<Vec<QCol>, ExecError> {
    // v1.39: a data-modifying CTE body describes its RETURNING list
    // (an empty RETURNING list means zero columns).
    let cols: Vec<(String, ColType)> = match &cte.body {
        CteBody::Simple(s) => {
            describe_select_outer(eng, snap, own, session, s, earlier, &[], outer_schemas)?
        }
        CteBody::Union { left, .. } => {
            describe_select_outer(eng, snap, own, session, left, earlier, &[], outer_schemas)?
        }
        CteBody::Dml(stmt) => describe_cte_dml(eng, snap, own, session, stmt)?,
    };
    // v0.23: more column aliases than CTE output columns is 42601.
    check_col_alias_arity(&cte.name, cols.len(), &cte.col_aliases)?;
    Ok(cols
        .into_iter()
        .enumerate()
        .map(|(i, (name, ty))| QCol {
            qual: cte.name.clone(),
            name: cte.col_aliases.get(i).cloned().unwrap_or(name),
            ty,

            hidden: false,
            src_ord: 0,
        })
        .collect())
}

/// (name, type) of every output column. Used by Describe and by execution
/// itself, so the two can never disagree.
pub(crate) fn describe_select(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    stmt: &SelectStmt,
    bindings: &[Rc<CteBinding>],
    outer_schemas: &[&[QCol]],
) -> Result<Vec<(String, ColType)>, ExecError> {
    describe_select_outer(eng, snap, own, session, stmt, &[], bindings, outer_schemas)
}

/// v0.44: describe a set-operation root: describe every branch, require
/// equal column counts, resolve a common type per column. Names come
/// from the leftmost branch. `visible` already includes the carrier's
/// WITH.
pub(crate) fn describe_set_op(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    root: &SetOpRoot,
    visible: &[CteDef],
    bindings: &[Rc<CteBinding>],
    outer_schemas: &[&[QCol]],
) -> Result<Vec<(String, ColType)>, ExecError> {
    let mut out = describe_select_outer(
        eng,
        snap,
        own,
        session,
        &root.left,
        visible,
        bindings,
        outer_schemas,
    )?;
    // v2.35: PG19 select_common_type treats a bare NULL literal arm
    // as type `unknown`, which coerces to the other arm's type; the
    // engine types a bare NULL as Text, which made
    // `... ::composite UNION ALL SELECT NULL ...` fail 42804
    // (Composite vs Text). Track per-column "only unknown arms so
    // far" from the branch item shapes.
    fn null_cols(stmt: &SelectStmt, n: usize) -> Option<Vec<bool>> {
        if stmt.set_op.is_some() || stmt.items.len() != n {
            return None;
        }
        let mut v = Vec::with_capacity(n);
        for it in &stmt.items {
            v.push(matches!(
                it,
                SelectItem::Expr {
                    expr: Expr::Literal(Literal::Null),
                    ..
                }
            ));
        }
        Some(v)
    }
    let mut unknown_only: Option<Vec<bool>> = null_cols(&root.left, out.len());
    for b in &root.chain {
        let op_name = match b.op {
            SetOpKind::Union => "UNION",
            SetOpKind::Intersect => "INTERSECT",
            SetOpKind::Except => "EXCEPT",
        };
        let r = describe_select_outer(
            eng,
            snap,
            own,
            session,
            &b.right,
            visible,
            bindings,
            outer_schemas,
        )?;
        if r.len() != out.len() {
            return Err(exec_err(
                "42804",
                format!("each {op_name} query must have the same number of columns"),
            ));
        }
        let branch_nulls = null_cols(&b.right, out.len());
        let mut resolved: Vec<ColType> = Vec::with_capacity(out.len());
        for (i, ((_, lty), (_, rty))) in out.iter().zip(r.iter()).enumerate() {
            let left_unknown = unknown_only.as_ref().map(|v| v[i]).unwrap_or(false);
            let right_unknown = branch_nulls.as_ref().map(|v| v[i]).unwrap_or(false);
            if left_unknown && !right_unknown {
                resolved.push(*rty);
            } else if right_unknown && !left_unknown {
                resolved.push(*lty);
            } else {
                resolved.push(common_supertype(op_name, lty, rty)?);
            }
        }
        for (i, ty) in resolved.into_iter().enumerate() {
            out[i].1 = ty;
        }
        unknown_only = match (unknown_only.take(), branch_nulls) {
            (Some(a), Some(bn)) => Some(a.iter().zip(bn.iter()).map(|(x, y)| *x && *y).collect()),
            _ => None,
        };
    }
    Ok(out)
}

/// v0.10: `outer` holds the CTE definitions visible from enclosing query
/// levels (innermost last); the query's own WITH list is appended, so a
/// CTE body only sees outer CTEs and earlier siblings.
/// v2.35: the (name, type) field list of a named rowtype — a
/// composite type, a table's rowtype, or a view's rowtype — or None
/// when the name does not resolve to one.
pub(crate) fn composite_fields_of_type_name(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    name: &str,
) -> Option<Vec<(String, ColType)>> {
    if let Some(st) = eng.db.find_type(name) {
        if st.domain.is_none() {
            if let Some(fields) = &st.composite {
                return Some(
                    fields
                        .iter()
                        .map(|(n, ct, _)| (n.clone(), ct.clone()))
                        .collect(),
                );
            }
        }
        return None;
    }
    if let Some(t) = eng.db.find_table(name, snap, &[own], session) {
        return Some(
            t.columns
                .iter()
                .map(|(n, ct)| (n.clone(), ct.clone()))
                .collect(),
        );
    }
    if eng.db.find_view(name, snap, own).is_some() {
        if let Ok(cols) = super::viewdml::view_columns_of_db(eng, snap, own, session, name) {
            return Some(cols);
        }
    }
    None
}

/// v2.35: field list for a `(expr).*` composite-star item, resolved
/// from the expression's shape: an explicit named cast, a whole-row
/// reference, a composite column produced by a RETURNS TABLE
/// function (its declared column type names), or a direct composite
/// function call. None when the shape is not statically resolvable.
#[allow(clippy::too_many_arguments)]
pub(crate) fn composite_star_fields(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    expr: &Expr,
) -> Option<Vec<(String, ColType)>> {
    match expr {
        Expr::CastNamed { name, .. } => {
            composite_fields_of_type_name(eng, snap, own, session, name)
        }
        Expr::WholeRow { qual } => {
            let cols: Vec<(String, ColType)> = schemas
                .iter()
                .flat_map(|s| s.iter())
                .filter(|c| &c.qual == qual && !c.hidden)
                .map(|c| (c.name.clone(), c.ty.clone()))
                .collect();
            if cols.is_empty() { None } else { Some(cols) }
        }
        Expr::Column { table, name } => {
            let qual = table.clone().unwrap_or_default();
            // A RETURNS TABLE function's declared column types carry
            // the composite type name the QCol itself dropped.
            for defs in eng.db.functions.values() {
                for def in defs {
                    if !qual.is_empty()
                        && def.name != qual
                        && def.name.rsplit('.').next().unwrap_or(&def.name) != qual.as_str()
                    {
                        continue;
                    }
                    for (cn, tn) in &def.table_cols {
                        if cn == name {
                            if let Some(f) =
                                composite_fields_of_type_name(eng, snap, own, session, tn)
                            {
                                return Some(f);
                            }
                        }
                    }
                }
            }
            None
        }
        Expr::Func { name, args, .. } => {
            // v2.38: (jsonb_populate_record(NULL::t, ...)).* expands
            // to t's fields (the base argument's named type).
            if super::funcs::is_json_record_function(name) && name.contains("populate") {
                if let Some(Expr::CastNamed { name: tn, .. }) = args.first() {
                    if let Some(f) = composite_fields_of_type_name(eng, snap, own, session, tn) {
                        return Some(f);
                    }
                }
            }
            for defs in eng.db.functions.values() {
                for def in defs {
                    if def.name == *name
                        || def.name.rsplit('.').next().unwrap_or(&def.name) == name.as_str()
                    {
                        if !def.table_cols.is_empty() {
                            let mut out = Vec::new();
                            for (cn, tn) in &def.table_cols {
                                let ct = super::ddl_func::resolve_func_type_name(
                                    eng, snap, own, session, tn,
                                )
                                .unwrap_or(ColType::Text);
                                out.push((cn.clone(), ct));
                            }
                            return Some(out);
                        }
                        // v2.57: OUT/INOUT parameters are the
                        // expansion fields for a record-returning
                        // function (PG19: `(f()).*` over a function
                        // with OUT params yields the output tuple).
                        if def.has_outputs() {
                            let out: Vec<(String, ColType)> = crate::exec::fdef_output_defs(def)
                                .iter()
                                .map(|o| {
                                    let ct = super::ddl_func::resolve_func_type_name(
                                        eng,
                                        snap,
                                        own,
                                        session,
                                        &o.type_name,
                                    )
                                    .unwrap_or(ColType::Text);
                                    (o.name.clone(), ct)
                                })
                                .collect();
                            if !out.is_empty() {
                                return Some(out);
                            }
                        }
                        return composite_fields_of_type_name(
                            eng,
                            snap,
                            own,
                            session,
                            &def.ret_type,
                        );
                    }
                }
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn describe_select_outer(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    stmt: &SelectStmt,
    outer: &[CteDef],
    bindings: &[Rc<CteBinding>],
    outer_schemas: &[&[QCol]],
) -> Result<Vec<(String, ColType)>, ExecError> {
    let mut visible: Vec<CteDef> = outer.to_vec();
    visible.extend(stmt.with.iter().cloned());
    // v0.44: a set-operation carrier describes via its branches: names
    // from the leftmost branch, types resolved per column. The carrier's
    // WITH (now in `visible`) applies to every branch.
    if let Some(root) = &stmt.set_op {
        return describe_set_op(
            eng,
            snap,
            own,
            session,
            root,
            &visible,
            bindings,
            outer_schemas,
        );
    }
    let schemas = from_schemas(
        eng,
        snap,
        own,
        session,
        &stmt.from,
        &visible,
        bindings,
        outer_schemas,
        &[],
    )?;
    let refs: Vec<&[QCol]> = schemas.iter().map(|s| s.as_slice()).collect();
    let mut out = Vec::new();
    for item in &stmt.items {
        match item {
            SelectItem::All => {
                for s in &schemas {
                    // v0.23: hidden columns are skipped by `*`.
                    for c in s.iter().filter(|c| !c.hidden) {
                        out.push((c.name.clone(), c.ty.clone()));
                    }
                }
            }
            SelectItem::AllOf(qual) => {
                // v0.23: expand in the qualifier's source-column order.
                let mut any = false;
                for s in &schemas {
                    for i in qual_star_order(s, qual) {
                        let c = &s[i];
                        out.push((c.name.clone(), c.ty.clone()));
                        any = true;
                    }
                }
                if !any {
                    return Err(exec_err(
                        "42P01",
                        format!("missing FROM-clause entry for table \"{}\"", qual),
                    ));
                }
            }
            SelectItem::CompositeStar(expr) => {
                // v2.35: `(expr).*` expands to the rowtype's fields.
                match composite_star_fields(eng, snap, own, session, &refs, expr) {
                    Some(fields) => out.extend(fields),
                    None => {
                        let ty = expr_type(
                            eng,
                            snap,
                            own,
                            session,
                            &refs,
                            outer_schemas,
                            &visible,
                            expr,
                        )?;
                        return Err(exec_err(
                            "42804",
                            format!(
                                "column notation .star applied to type {}, which is not a composite type",
                                ty.sql_name()
                            ),
                        ));
                    }
                }
            }
            SelectItem::Expr { expr, alias } => {
                let ty = expr_type(
                    eng,
                    snap,
                    own,
                    session,
                    &refs,
                    outer_schemas,
                    &visible,
                    expr,
                )?;
                let name = alias.clone().unwrap_or_else(|| expr_col_name(expr));
                out.push((name, ty));
            }
        }
    }
    Ok(out)
}

/// Default output column name when there is no alias: the column name for
/// bare refs, the function name for aggregates, the type name for casts
/// (v0.14, like Postgres), `?column?` otherwise.
/// v0.37: PG19's `FigureColnameInternal` (parse_target.c) with its
/// confidence strength: 2 = good name (column, function), 1 =
/// second-best (a cast falling back to the type name), 0 = no
/// information (`?column?`). A cast keeps its argument's name only at
/// strength 2; otherwise the type name wins (`'x'::text` -> `text`,
/// `'x'::text::varchar` -> `varchar`).
pub(crate) fn expr_col_name_strength(e: &Expr) -> (String, u8) {
    match e {
        Expr::Column { name, .. } => (name.clone(), 2),
        // v2.21: a COLLATE wrapper is transparent for naming (PG
        // FigureColname sees through CollateClause).
        Expr::Collate { expr, .. } => expr_col_name_strength(expr),
        Expr::CollationFor { .. } => ("pg_collation_for".to_string(), 2),
        // v0.73: PG19 names an unaliased whole-row Var after the range
        // (`SELECT tbl` -> `tbl`).
        Expr::WholeRow { qual } => (qual.clone(), 2),
        // v0.73: PG19 names a scalar subquery's output column after the
        // subquery's own output column (`SELECT (SELECT view_a)` -> `view_a`).
        Expr::ScalarSub(sub) => match sub.items.as_slice() {
            [crate::sql::SelectItem::Expr { expr, alias }] => {
                if let Some(a) = alias {
                    (a.clone(), 2)
                } else {
                    expr_col_name_strength(expr)
                }
            }
            _ => ("?column?".to_string(), 0),
        },
        // v2.41: PG names the column after the written aggregate name
        // (var_samp, stddev_samp, every), not the canonical AggFunc.
        Expr::Agg { func, written, .. } => (
            written.clone().unwrap_or_else(|| func.name().to_string()),
            2,
        ),
        // v1.30: PG19 names the column after the ordered-set
        // aggregate (`FigureColName`: the FuncCall name).
        Expr::WithinGroup { func, .. } => (func.name().to_string(), 2),
        // v1.91: PG FigureColname for a TypeCast is the type name
        // (strength 1, so a strength-2 inner name wins, exactly like
        // the builtin Cast arm below): `'...'::textrange` -> `textrange`.
        Expr::CastNamed { expr, name } => {
            let (inner, s) = expr_col_name_strength(expr);
            if s <= 1 {
                // v1.96: an array type's internal name (_int8) names
                // the column after its element type (PG19
                // FigureColname for TypeCast): '{1}'::int4[]::int8[]
                // -> "int8".
                (name.strip_prefix('_').unwrap_or(name).to_string(), 1)
            } else {
                (inner, s)
            }
        }
        Expr::Cast {
            expr, to, written, ..
        } => {
            // v0.93: a func-style cast (`float8(q1)`) is named after the
            // type name as written (PG19 treats the type-named call like
            // a function call for output naming).
            if let Some(w) = written {
                return (w.clone(), 2);
            }
            let (inner, s) = expr_col_name_strength(expr);
            if s <= 1 {
                // v1.96: array casts name the column after the
                // element type (PG19 FigureColname): ::int8[] -> int8.
                let tn = to.pg_typname();
                (tn.strip_prefix('_').map(|s| s.to_string()).unwrap_or(tn), 1)
            } else {
                (inner, s)
            }
        }
        // v1.93: the bit-typmod cast wrap is a TypeCast for naming:
        // the inner name wins at strength 2, else "bit" at strength 1.
        Expr::Func { name, args } if name == "__bit_typmod_cast" => {
            let (inner, s) = expr_col_name_strength(&args[0]);
            if s <= 1 {
                ("bit".to_string(), 1)
            } else {
                (inner, s)
            }
        }
        // v0.18: function calls are named after the function (SELECT sqrt(2) -> "sqrt").
        // v1.85: SQL/JSON desugars present under their public names.
        Expr::Func { name, .. } if name.starts_with("__sqljson_") => (
            match name.as_str() {
                "__sqljson_value" => "json_value",
                "__sqljson_query" => "json_query",
                _ => "json_exists",
            }
            .to_string(),
            2,
        ),
        // v1.90: SQL/JSON constructor desugars present under their
        // public names (IS JSON is a predicate: PG names it ?column?,
        // which the generic fallback below already yields for
        // non-Func nodes; __is_json keeps strength 0 here so a
        // surrounding cast does not inherit a bogus name).
        Expr::Func { name, .. } if name.starts_with("__json_") => (
            match name.as_str() {
                "__json_parse" => "json",
                "__json_scalar" => "json_scalar",
                "__json_serialize" => "json_serialize",
                "__json_object" => "json_object",
                "__json_array" => "json_array",
                _ => "?column?",
            }
            .to_string(),
            2,
        ),
        Expr::Func { name, .. } if name == "__is_json" => ("?column?".to_string(), 0),
        // v2.42: SQL/XML desugars present under their public names;
        // IS [NOT] DOCUMENT is a predicate (?column? in PG).
        Expr::Func { name, .. } if name == "__xml_is_document" => ("?column?".to_string(), 0),
        Expr::Func { name, .. } if name.starts_with("__xml") => (
            match name.as_str() {
                "__xmlelement" => "xmlelement",
                "__xmlforest" => "xmlforest",
                "__xmlparse" => "xmlparse",
                "__xmlserialize" => "xmlserialize",
                "__xmlpi" => "xmlpi",
                "__xmlroot" => "xmlroot",
                "__xmlexists" => "xmlexists",
                _ => "?column?",
            }
            .to_string(),
            2,
        ),
        // v2.40: the quantified-comparison desugar is an operator
        // expression in PG — its column is ?column?, not the hidden
        // builtin's name.
        Expr::Func { name, .. } if name == "__any_all_array" => ("?column?".to_string(), 0),
        // v1.94: operator desugars (`<->` / `!!`) are not function
        // calls in PG's FigureColname — the column is ?column?.
        Expr::Func { name, .. } if name == "__tsquery_phrase" || name == "__tsquery_not" => {
            ("?column?".to_string(), 0)
        }
        // v2.41: DISTINCT / FILTER markers name the column after
        // the wrapped call (PG names it after the aggregate).
        Expr::Func { name, args } if name == "__agg_distinct" || name == "__agg_filter" => {
            expr_col_name_strength(&args[0])
        }
        // v2.41: aggregate ORDER BY marker — column named after the
        // wrapped call.
        Expr::Func { name, args } if name == "__agg_order" => expr_col_name_strength(&args[0]),
        // v2.41: WITHIN GROUP marker — the column takes the
        // aggregate's name (args[0] may itself be FILTER-wrapped).
        Expr::Func { name, args } if name == "__within_group" => {
            let inner = match &args[0] {
                Expr::Func { name: n, args: a } if n == "__agg_filter" => &a[0],
                other => other,
            };
            expr_col_name_strength(inner)
        }
        // v2.33: PG names the column by the bare function name — a
        // schema qualifier in the call is not part of it.
        Expr::Func { name, .. } => (name.rsplit('.').next().unwrap_or(name).to_string(), 2),
        // v0.55: PG names an unaliased CASE output column "case".
        // v1.96 (parse_target.c T_CaseExpr): the name comes from the
        // ELSE result when it carries one (strength > 1), else "case"
        // at strength 1.
        Expr::Case { else_, .. } => match else_ {
            Some(e) => {
                let (n, s) = expr_col_name_strength(e);
                if s <= 1 {
                    ("case".to_string(), 1)
                } else {
                    (n, s)
                }
            }
            None => ("case".to_string(), 1),
        },
        // v1.43: PG19's `FigureColnameInternal` (parse_target.c,
        // `T_RowExpr`): "make ROW() act like a function" — the column
        // name is "row" at strength 2 (so a cast over ROW() keeps
        // "row", like PG).
        Expr::Row(..) => ("row".to_string(), 2),
        // v1.23: PG19's `FigureColnameInternal` for `T_A_Indirection`
        // (parse_target.c): a subscript/slice chain with no field name
        // in the indirection takes its column name from the operand, so
        // `(SELECT ARRAY[1,2,3])[1]` and `(array[1,2])[(SELECT 1)]` are
        // named `array`, while `arr[1]` keeps the column name `arr`.
        Expr::Subscript { array, .. } => expr_col_name_strength(array),
        Expr::Slice { array, .. } => expr_col_name_strength(array),
        // v2.38: PG19 FigureColname for A_Indirection ending in a
        // field name: the column takes the field's name (covers both
        // composite field access and function-call notation).
        Expr::FieldAccess { field, .. } => (field.clone(), 2),
        // v1.23: PG19 names an `ARRAY[...]` constructor `array`
        // (`FigureColnameInternal`, `T_A_ArrayExpr` case).
        Expr::ArrayCtor { .. } => ("array".to_string(), 2),
        // v1.23: PG19 names `ARRAY(subselect)` `array`
        // (`FigureColnameInternal`, `T_SubLink`/`ARRAY_SUBLINK` case).
        Expr::ArraySubquery(_) => ("array".to_string(), 2),
        // v1.90: PG names a JSON_ARRAY(subquery) column `json_array`.
        Expr::JsonArraySubq { .. } => ("json_array".to_string(), 2),
        // PG names an unaliased window-function column after the
        // function (FigureColnameInternal T_WindowFunc / T_Aggref).
        Expr::Window { func, written, .. } => (
            match func {
                // v2.39: the name as written (var_samp / stddev_samp
                // keep their own names, not the canonical
                // variance / stddev of the shared AggFunc).
                crate::sql::WindowFunc::Agg(f) => {
                    written.clone().unwrap_or_else(|| f.name().to_string())
                }
                crate::sql::WindowFunc::RowNumber => "row_number".to_string(),
                crate::sql::WindowFunc::Rank => "rank".to_string(),
                crate::sql::WindowFunc::DenseRank => "dense_rank".to_string(),
                crate::sql::WindowFunc::PercentRank => "percent_rank".to_string(),
                crate::sql::WindowFunc::CumeDist => "cume_dist".to_string(),
                crate::sql::WindowFunc::Ntile => "ntile".to_string(),
                crate::sql::WindowFunc::Lag => "lag".to_string(),
                crate::sql::WindowFunc::Lead => "lead".to_string(),
                crate::sql::WindowFunc::FirstValue => "first_value".to_string(),
                crate::sql::WindowFunc::LastValue => "last_value".to_string(),
                crate::sql::WindowFunc::NthValue => "nth_value".to_string(),
                crate::sql::WindowFunc::User(n) => n.clone(),
            },
            2,
        ),
        // v0.75: PG names an unaliased EXISTS output column "exists".
        Expr::Exists { .. } => ("exists".to_string(), 2),
        // v1.86: PG names an EXTRACT output column "extract"
        // (FigureColnameInternal T_ValueFunction? no — extract is a
        // SQLValueFunction-like special: parse_target.c names it
        // "extract"), and an AT TIME ZONE expression takes its
        // operand's name (it is a timezone-shifted column value).
        Expr::Extract { .. } => ("extract".to_string(), 2),
        // PG: AT TIME ZONE is the timezone() function call internally
        // — the output column is named "timezone".
        Expr::AtTimeZone { .. } => ("timezone".to_string(), 2),
        // v1.86: typed datetime literals name their column after the
        // type (PG TypeCast FigureColname), strength 1 so an outer
        // cast/qualifier wins.
        Expr::Literal(lit) => match lit {
            crate::sql::Literal::Date(_) => ("date".to_string(), 1),
            crate::sql::Literal::Timestamp(_) => ("timestamp".to_string(), 1),
            crate::sql::Literal::Timestamptz(_) => ("timestamptz".to_string(), 1),
            crate::sql::Literal::Time(_) => ("time".to_string(), 1),
            crate::sql::Literal::TimeTz(..) => ("timetz".to_string(), 1),
            crate::sql::Literal::Interval(_) => ("interval".to_string(), 1),
            _ => ("?column?".to_string(), 0),
        },
        _ => ("?column?".to_string(), 0),
    }
}

pub(crate) fn expr_col_name(e: &Expr) -> String {
    expr_col_name_strength(e).0
}

/// v2.65: the pg_type typname for a column type (int4, int8,
/// text, ...) — FigureColname for CAST and regtype-style displays.
pub(crate) fn coltype_pg_name(ct: &ColType) -> String {
    match ct {
        ColType::SmallInt => "int2".to_string(),
        ColType::Int => "int4".to_string(),
        ColType::BigInt => "int8".to_string(),
        ColType::Float4 => "float4".to_string(),
        ColType::Float => "float8".to_string(),
        ColType::Numeric(_) => "numeric".to_string(),
        ColType::Text => "text".to_string(),
        ColType::Varchar(_) => "varchar".to_string(),
        ColType::Char(_) => "bpchar".to_string(),
        ColType::Bool => "bool".to_string(),
        ColType::Date => "date".to_string(),
        ColType::Timestamp => "timestamp".to_string(),
        ColType::Timestamptz => "timestamptz".to_string(),
        ColType::Interval => "interval".to_string(),
        ColType::Bytea => "bytea".to_string(),
        ColType::Uuid => "uuid".to_string(),
        other => format!("{:?}", other).to_lowercase(),
    }
}

pub(crate) fn expr_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
    e: &Expr,
) -> Result<ColType, ExecError> {
    match e {
        // v0.95: a named arg has its inner expression's type.
        Expr::NamedArg { expr, .. } => {
            expr_type(eng, snap, own, session, schemas, outer, ctes, expr)
        }
        // v2.21: COLLATE keeps the operand type; COLLATION FOR is name.
        Expr::Collate { expr, .. } => {
            expr_type(eng, snap, own, session, schemas, outer, ctes, expr)
        }
        Expr::CollationFor { .. } => Ok(ColType::Name),
        // v2.47: WHERE CURRENT OF is a boolean clause.
        Expr::CurrentOf(_) => Ok(ColType::Bool),
        Expr::Column { table, name } => {
            // v0.73: PG19 correlated references — a subquery's expressions
            // resolve against the enclosing query's ranges after its own
            // (ambiguity is reported per level, like PG).
            let scopes: Vec<Scope> = schemas
                .iter()
                .map(|s| Scope {
                    schema: s,
                    row: &[],
                    prov: None,
                })
                .collect();
            let oscopes: Vec<Scope> = outer
                .iter()
                .map(|s| Scope {
                    schema: s,
                    row: &[],
                    prov: None,
                })
                .collect();
            // v0.73: PG19 whole-row fallback (see eval_expr): a bare range
            // name has the `record` pseudo-type.
            let is_range = |ss: &[&[QCol]]| {
                table.is_none() && ss.iter().any(|s| s.iter().any(|c| c.qual == *name))
            };
            match resolve_col(&scopes, table.as_deref(), name) {
                Ok((si, ci)) => Ok(schemas[si][ci].ty.clone()),
                Err(e) if e.code == "42703" => {
                    // v1.13: `tableoid` system column — typed as integer
                    // (the OID; PG's `oid` displays as a number, like our
                    // pg_class.oid). A user column wins (resolved above).
                    if name == "tableoid" {
                        return Ok(ColType::Int);
                    }
                    // v1.17: `xmin`/`xmax` system columns — typed as xid
                    // (OID 28), like PG.
                    if name == "xmin" || name == "xmax" {
                        return Ok(ColType::Xid);
                    }
                    // v1.40: `ctid` system column — typed as tid (OID
                    // 27), like PG. `cmin`/`cmax` are typed as xid
                    // (see eval_cmin_cmax for why).
                    if name == "ctid" {
                        return Ok(ColType::Tid);
                    }
                    if name == "cmin" || name == "cmax" {
                        return Ok(ColType::Xid);
                    }
                    match resolve_col(&oscopes, table.as_deref(), name) {
                        Ok((si, ci)) => Ok(outer[si][ci].ty.clone()),
                        Err(e2) => {
                            if e2.code == "42703" && (is_range(schemas) || is_range(outer)) {
                                return Ok(ColType::Record);
                            }
                            Err(if e2.code == "42703" { e } else { e2 })
                        }
                    }
                }
                Err(e) => Err(e),
            }
        }
        // v0.73: a whole-row Var has PG's `record` pseudo-type (the
        // per-table rowtype OID is a documented gap; 2249 is genuine).
        // An unknown qualifier is PG19's 42703.
        Expr::WholeRow { qual } => {
            // v0.73: a correlated whole-row Var may name an outer range.
            if !schemas.iter().any(|s| s.iter().any(|c| c.qual == *qual))
                && !outer.iter().any(|s| s.iter().any(|c| c.qual == *qual))
            {
                return Err(exec_err(
                    "42703",
                    format!("missing FROM-clause entry for table \"{qual}\""),
                ));
            }
            Ok(ColType::Record)
        }
        // Pre-resolved: the type lives at the same position in the schemas.
        Expr::ResolvedCol { frame, idx } => schemas
            .get(*frame)
            .and_then(|s| s.get(*idx))
            .map(|c| c.ty.clone())
            .ok_or_else(|| exec_err("XX000", "internal error: resolved column out of range")),
        Expr::Literal(lit) => Ok(lit.col_type()),
        Expr::Param(n) => Err(exec_err("42P02", format!("there is no parameter ${}", n))),
        Expr::Arith { op, left, right } => {
            let ta = arith_operand_type(eng, snap, own, session, schemas, outer, ctes, left, *op)?;
            let tb = arith_operand_type(eng, snap, own, session, schemas, outer, ctes, right, *op)?;
            combine_arith_types(*op, ta, tb)
        }
        Expr::Cast { to, .. } => Ok(*to),
        // v1.86: AT TIME ZONE flips the zone-ness of the operand
        // type (PG19: timestamptz->timestamp, timestamp->timestamptz,
        // timetz->time, time->timetz, date->timestamptz).
        Expr::AtTimeZone { expr, .. } => {
            let inner = expr_type(eng, snap, own, session, schemas, outer, ctes, expr)?;
            Ok(match inner {
                ColType::Timestamptz => ColType::Timestamp,
                ColType::Timestamp => ColType::Timestamptz,
                ColType::TimeTz => ColType::Time,
                ColType::Time => ColType::TimeTz,
                ColType::Date => ColType::Timestamptz,
                // v2.53: an unknown-typed literal resolves to
                // timestamptz, so the result is a plain timestamp.
                ColType::Text | ColType::Char(_) | ColType::Varchar(_) => ColType::Timestamp,
                other => other,
            })
        }
        // v0.81: `ROW(a, b, ...)` evaluates to a composite record value.
        Expr::Row(elems) => {
            for e in elems {
                expr_type(eng, snap, own, session, schemas, outer, ctes, e)?;
            }
            Ok(ColType::Record)
        }
        // v0.81: `expr::named_composite` — the name must denote a defined
        // composite type (42704 otherwise, like the execution-time check
        // in eval_cast_named); the result is the named composite marker.
        // v0.85: a domain name is also accepted — the cast's result type
        // is the domain's base type.
        Expr::CastNamed { expr, name } => {
            expr_type(eng, snap, own, session, schemas, outer, ctes, expr)?;
            // v1.96: builtin cast-only types handled inside
            // eval_cast_named (aclitem rides as text; regrole as oid).
            match name.as_str() {
                // v2.65: `x::unknown` — unknown is a real PG type;
                // its values ride as text (a view column resolves
                // unknown to text, PG19 parse_type.c).
                "unknown" | "pg_catalog.unknown" => return Ok(ColType::Text),
                "aclitem" => return Ok(ColType::Text),
                // v2.35: PG's statistics payload types ride as text
                // (their input validators live in pg_input.rs).
                "pg_ndistinct"
                | "pg_dependencies"
                | "pg_catalog.pg_ndistinct"
                | "pg_catalog.pg_dependencies" => return Ok(ColType::Text),
                "regrole" => return Ok(ColType::Int),
                // v2.34: `::oid` rides the named path (v2.15) so its
                // result type is oid; regprocedure likewise.
                "oid" => return Ok(ColType::Oid),
                // v2.59: regtype/regproc/regclass casts ride the named
                // path too (eval_cast_named handles them since v2.50);
                // without these arms any `x::regtype` in a projection
                // died 42704 at describe time.
                "regtype" => return Ok(ColType::Oid),
                "regproc" => return Ok(ColType::Regproc),
                "regclass" => return Ok(ColType::Regclass),
                "regprocedure" => return Ok(ColType::Regprocedure),
                "regnamespace" => return Ok(ColType::Regnamespace),
                _ => {}
            }
            match eng.db.find_type(name) {
                Some(st) if st.composite.is_some() => Ok(ColType::Composite),
                // v2.50: casts to enum types.
                Some(st) if st.enum_labels.is_some() => Ok(ColType::Enum),
                // v1.88: casts to user-defined range types.
                Some(st) if st.range.is_some() => {
                    let (elem, multi) = st.range.expect("range branch");
                    Ok(if multi {
                        ColType::Multirange(elem)
                    } else {
                        ColType::Range(elem)
                    })
                }
                Some(st) => match st.domain.as_ref() {
                    Some(dom) => Ok(dom.base.clone()),
                    // v1.38: LIKE types carry their base's physical
                    // type (a `::xfloat4` value is physically a
                    // float4); unknown shells still 42704.
                    None => match st.like_base.as_deref() {
                        Some(base) => crate::sql::coltype_by_name(base).map_err(|_| {
                            exec_err("42704", format!("type \"{}\" does not exist", name))
                        }),
                        None => Err(exec_err(
                            "42704",
                            format!("type \"{}\" does not exist", name),
                        )),
                    },
                },
                _ => {
                    // v0.86: table rowtypes (PG19: every table has a
                    // composite rowtype).
                    if eng.db.find_table(name, snap, &[own], session).is_some() {
                        return Ok(ColType::Composite);
                    }
                    // v2.35: view rowtypes likewise.
                    if eng.db.find_view(name, snap, own).is_some() {
                        return Ok(ColType::Composite);
                    }
                    Err(exec_err(
                        "42704",
                        format!("type \"{}\" does not exist", name),
                    ))
                }
            }
        }
        // v0.81: `(expr).field` — on a `ROW(...)` literal the field
        // resolves positionally to the element's type (42703 for an
        // unknown field, like execution); other composites carry PG's
        // record pseudo-type since the field type isn't tracked.
        Expr::FieldAccess { expr, field } => {
            if let Expr::Row(elems) = &**expr {
                for (i, e) in elems.iter().enumerate() {
                    if field == &format!("f{}", i + 1) {
                        return expr_type(eng, snap, own, session, schemas, outer, ctes, e);
                    }
                }
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" not found in record", field),
                ));
            }
            let base_ty = expr_type(eng, snap, own, session, schemas, outer, ctes, expr)?;
            // v2.38: function-call notation on a non-composite base
            // (see eval's FieldAccess arm): type as the function.
            if !matches!(base_ty, ColType::Record | ColType::Composite) {
                // v2.38: `(x).typename` cast notation types as the cast.
                if let Ok(t) = crate::sql::coltype_by_name(field) {
                    return Ok(t);
                }
                if let Ok(t) = func_result_type(
                    field,
                    std::slice::from_ref(expr),
                    eng,
                    snap,
                    own,
                    session,
                    schemas,
                    outer,
                    ctes,
                ) {
                    return Ok(t);
                }
            }
            Ok(ColType::Record)
        }
        Expr::BitNot(x) => {
            // v0.25: `~smallint`/`~int` -> int, `~bigint` -> bigint (PG
            // promotes smallint, having no int2not).
            // v0.53: `~ NULL` is NULL::int (PG resolves the unknown-type
            // NULL to int4 for `~`); eval_bitnot_val already NULL-propagates.
            if matches!(**x, Expr::Literal(Literal::Null)) {
                return Ok(ColType::Int);
            }
            match expr_type(eng, snap, own, session, schemas, outer, ctes, x)? {
                ColType::BigInt => Ok(ColType::BigInt),
                ColType::SmallInt | ColType::Int => Ok(ColType::Int),
                // v1.93: PG19 varbit.c `bitnot` — ~bit is bit.
                ColType::Bit => Ok(ColType::Bit),
                t => Err(exec_err(
                    "42883",
                    format!("operator does not exist: ~ {}", t.sql_name()),
                )),
            }
        }
        Expr::Neg(x) => {
            // v0.53: PG19 doNegate preserves the operand type (`-int2`
            // stays int2 — the old `0 - x` desugar widened it to int).
            // An unknown-type (text) literal resolves to integer, as
            // the old `0 - text` typing did.
            match expr_type(eng, snap, own, session, schemas, outer, ctes, x)? {
                t @ (ColType::SmallInt
                | ColType::Int
                | ColType::BigInt
                | ColType::Float4
                | ColType::Float
                | ColType::Interval
                | ColType::Numeric(..)) => Ok(t),
                ColType::Text => Ok(ColType::Int),
                t => Err(exec_err(
                    "42883",
                    format!("operator does not exist: - {}", t.sql_name()),
                )),
            }
        }
        // v0.55: PG19 CASE result type = common type of all result
        // arms (+ ELSE). For simple CASE, the operand and WHEN keys
        // must additionally share a comparable type (unknown/NULL
        // literals don't constrain, like PG's unknown-type coercion).
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(op) = operand {
                let mut cmp_acc: Option<ColType> = None;
                let mut keys: Vec<&Expr> = Vec::with_capacity(whens.len() + 1);
                keys.push(op);
                for (k, _) in whens.iter() {
                    keys.push(k);
                }
                for k in keys {
                    if matches!(
                        k,
                        Expr::Literal(Literal::Null) | Expr::Literal(Literal::Text(_))
                    ) {
                        continue;
                    }
                    let t = expr_type(eng, snap, own, session, schemas, outer, ctes, k)?;
                    cmp_acc = Some(match cmp_acc {
                        Some(a) => common_supertype("CASE", &a, &t)?,
                        None => t,
                    });
                }
            }
            case_result_type(eng, snap, own, session, schemas, outer, ctes, whens, else_)
        }
        // v1.93: bit || bit is bit concatenation (varbit.c bitcat);
        // every other || keeps the text rule.
        Expr::Concat(a, b) => {
            let ta = expr_type(eng, snap, own, session, schemas, outer, ctes, a);
            let tb = expr_type(eng, snap, own, session, schemas, outer, ctes, b);
            match (ta, tb) {
                (Ok(ColType::Bit), Ok(ColType::Bit)) => Ok(ColType::Bit),
                _ => Ok(ColType::Text),
            }
        }
        // v1.82: PG19 operator return types — `->`/`#>` are json,
        // `->>`/`#>>` are text.
        // v1.83: on a jsonb operand `->`/`#>` return jsonb, and the
        // containment/existence family returns boolean.
        Expr::JsonOp { op, left, .. } => Ok(if op.returns_bool() {
            ColType::Bool
        } else if op.returns_json() {
            match expr_type(eng, snap, own, session, schemas, outer, ctes, left) {
                Ok(ColType::Jsonb) => ColType::Jsonb,
                _ => ColType::Json,
            }
        } else {
            ColType::Text
        }),
        Expr::Cmp { .. }
        | Expr::And(_, _)
        | Expr::Or(_, _)
        | Expr::Not(_)
        | Expr::IsNull { .. }
        | Expr::IsBool { .. }
        | Expr::IsDistinctFrom { .. }
        | Expr::Like { .. }
        | Expr::Regex { .. }
        | Expr::Between { .. }
        | Expr::InSub { .. }
        | Expr::Quantified { .. }
        | Expr::Exists { .. } => Ok(ColType::Bool),
        // v0.87: user-defined operator — the return type comes from the
        // operator's procedure function.
        Expr::UserOp { op, left, right } => {
            let lt = expr_type(eng, snap, own, session, schemas, outer, ctes, left)?;
            let rt = expr_type(eng, snap, own, session, schemas, outer, ctes, right)?;
            // v2.58: geometry operators have fixed result types.
            if matches!(
                op.as_str(),
                "<->"
                    | "##"
                    | "?#"
                    | "?||"
                    | "?-|"
                    | "?-"
                    | "~="
                    | "<<|"
                    | "&<|"
                    | "|>>"
                    | "|&>"
                    | "<^"
                    | ">^"
            ) && matches!(
                lt,
                ColType::Point
                    | ColType::BoxGeo
                    | ColType::Circle
                    | ColType::Polygon
                    | ColType::Lseg
                    | ColType::PathGeo
                    | ColType::Line
            ) {
                return Ok(match op.as_str() {
                    "<->" => ColType::Float,
                    "##" => ColType::Point,
                    _ => ColType::Bool,
                });
            }
            // v2.62: PG19 text/bpchar pattern comparisons
            // (~<~, ~<=~, ~>~, ~>=~) are builtin bool operators.
            if matches!(op.as_str(), "~<~" | "~<=~" | "~>~" | "~>=~")
                && matches!(lt, ColType::Text | ColType::Char(_))
                && matches!(rt, ColType::Text | ColType::Char(_))
            {
                return Ok(ColType::Bool);
            }
            let (_, fdef) =
                resolve_user_operator(eng, op, &coltype_op_name(&lt), &coltype_op_name(&rt))
                    .ok_or_else(|| exec_err("42883", format!("operator does not exist: {}", op)))?;
            resolve_func_type_name(eng, snap, own, session, &fdef.ret_type)
        }
        Expr::Func { name, args } => {
            // v1.85: SQL/JSON DEFAULT restrictions are analysis-time
            // in PG — enforce them here too so they fire even when
            // the query returns zero rows (see eval_func).
            if name == "__sqljson_value" || name == "__sqljson_query" {
                for slot in [4usize, 6usize] {
                    if let Some(e) = args.get(slot) {
                        check_sqljson_default(eng, e)?;
                    }
                }
            }
            // v2.40: pg_statistic.stavaluesN is declared `anyarray`
            // in PG19's catalog, so an anyarray parameter cannot
            // determine an element type from it — an analysis-time
            // error in PG19 (enforce_generic_type_consistency),
            // raised here too so it fires even when pg_statistic
            // has no rows to evaluate (see the eval_func twin).
            if let Some(fdef) = super::eval::overload_for_argc(eng, name, args.len()) {
                let has_anyarray_param = (0..fdef.arg_types.len()).any(|i| {
                    fdef.arg_mode(i).is_input()
                        && fdef.arg_types[i]
                            .rsplit('.')
                            .next()
                            .unwrap_or(&fdef.arg_types[i])
                            .trim()
                            .eq_ignore_ascii_case("anyarray")
                });
                if has_anyarray_param {
                    for a in args {
                        if let Expr::Column { name: col, .. } = a {
                            let is_stavalues = matches!(
                                col.as_str(),
                                "stavalues1"
                                    | "stavalues2"
                                    | "stavalues3"
                                    | "stavalues4"
                                    | "stavalues5"
                            );
                            let in_statistic = schemas.iter().any(|s| {
                                s.iter().any(|c| {
                                    c.name == *col
                                        && c.qual
                                            .rsplit('.')
                                            .next()
                                            .unwrap_or(&c.qual)
                                            .eq_ignore_ascii_case("pg_statistic")
                                })
                            });
                            if is_stavalues && in_statistic {
                                return Err(exec_err(
                                    "42P13",
                                    "cannot determine element type of \"anyarray\" argument"
                                        .to_string(),
                                ));
                            }
                        }
                    }
                }
            }
            func_result_type(name, args, eng, snap, own, session, schemas, outer, ctes)
        }
        Expr::Extract { .. } => Ok(ColType::Numeric(None)),
        Expr::Agg {
            func,
            arg,
            distinct: _,
            arg2,
            ..
        } => agg_result_type(
            eng,
            snap,
            own,
            session,
            schemas,
            outer,
            ctes,
            *func,
            arg.as_deref(),
            arg2.as_deref(),
        ),
        // v1.30: PG19 ordered-set aggregate (WITHIN GROUP).
        Expr::WithinGroup {
            func,
            direct_args,
            within_order_by,
            ..
        } => within_group_result_type(
            eng,
            snap,
            own,
            session,
            schemas,
            outer,
            ctes,
            *func,
            direct_args,
            within_order_by,
        ),
        Expr::ScalarSub(sub) => {
            // v0.73: the subquery sees this level's ranges (plus any
            // enclosing ones) as correlated outer scopes.
            let mut sub_outer: Vec<&[QCol]> = Vec::with_capacity(schemas.len() + outer.len());
            sub_outer.extend_from_slice(schemas);
            sub_outer.extend_from_slice(outer);
            let cols = describe_select_outer(eng, snap, own, session, sub, ctes, &[], &sub_outer)?;
            if cols.len() != 1 {
                return Err(exec_err("42601", "subquery must return only one column"));
            }
            Ok(cols[0].clone().1)
        }
        // v1.90: JSON_ARRAY(subquery) — its RETURNING type (default
        // json), independent of the subquery's column type.
        Expr::JsonArraySubq { ret_ty, ret, .. } => Ok(match ret_ty {
            Some(t) => *t,
            None => match ret.as_deref() {
                Some(name) => super::jsontable::jt_static_leaf_type(
                    eng,
                    snap,
                    own,
                    session,
                    ColType::Composite,
                    &Some(name.to_string()),
                )?,
                None => ColType::Json,
            },
        }),
        // v0.78: `array(SELECT ...)` — a proper array type over the
        // subquery's (single) column type, with PG's array OID. Values
        // are still carried as the `{...}` literal text (exactly what
        // array_out puts on the wire); a Value::Array variant with
        // element-wise operations is future work.
        Expr::ArraySubquery(sub) => {
            let mut sub_outer: Vec<&[QCol]> = Vec::with_capacity(schemas.len() + outer.len());
            sub_outer.extend_from_slice(schemas);
            sub_outer.extend_from_slice(outer);
            let cols = describe_select_outer(eng, snap, own, session, sub, ctes, &[], &sub_outer)?;
            if cols.len() != 1 {
                return Err(exec_err("42601", "subquery must return only one column"));
            }
            let elem = cols[0].clone().1;
            // PG flattens nested arrays: `array(SELECT array(...))`
            // keeps the innermost element's array OID.
            Ok(ColType::Array(ArrayElem::of(&elem)))
        }
        // v0.79: real array expressions (mirror the runtime typing in
        // array_ctor_from_vals / eval_subscript_val / eval_slice_val so
        // RowDescription agrees with execution).
        Expr::ArrayCtor { elems, nested } => {
            let r = |e: &Expr| expr_type(eng, snap, own, session, schemas, outer, ctes, e);
            if elems.is_empty() {
                return Err(exec_err("42P08", "cannot determine type of empty array"));
            }
            if *nested {
                let mut elem_ty: Option<crate::storage::ArrayElem> = None;
                for e in elems {
                    match r(e)? {
                        ColType::Array(ae) => {
                            if let Some(prev) = elem_ty {
                                if prev != ae {
                                    return Err(exec_err(
                                        "22P02",
                                        "multidimensional arrays must have array expressions with matching dimensions",
                                    ));
                                }
                            } else {
                                elem_ty = Some(ae);
                            }
                        }
                        other => {
                            return Err(exec_err(
                                "22P02",
                                format!(
                                    "multidimensional arrays must have array expressions with matching dimensions, not {}",
                                    other.sql_name()
                                ),
                            ));
                        }
                    }
                }
                Ok(ColType::Array(
                    elem_ty.unwrap_or(crate::storage::ArrayElem::Text),
                ))
            } else {
                let mut acc: Option<ColType> = None;
                for e in elems {
                    // NULL literals don't constrain the common type
                    // (PG's unknown literals), mirroring
                    // array_ctor_from_vals.
                    if matches!(e, Expr::Literal(Literal::Null)) {
                        continue;
                    }
                    let t = r(e)?;
                    acc = Some(match acc {
                        Some(a) => common_supertype("ARRAY", &a, &t)?,
                        None => t,
                    });
                }
                let elem_ty = acc.unwrap_or(ColType::Text);
                Ok(ColType::Array(crate::storage::ArrayElem::of(&elem_ty)))
            }
        }
        Expr::Subscript { array, indices } => {
            match expr_type(eng, snap, own, session, schemas, outer, ctes, array)? {
                ColType::Array(e) => {
                    for i in indices {
                        check_array_index_type(eng, snap, own, session, schemas, outer, ctes, i)?;
                    }
                    Ok(elem_scalar_type(e))
                }
                // v2.38: jsonb subscripting (PG19 jsonb_subscript):
                // text key or integer index, result jsonb.
                ColType::Jsonb => Ok(ColType::Jsonb),
                // v2.50: a cast to an enum type may carry an array
                // value (`'{a,b}'::e[]` — CastNamed loses the `[]`),
                // so enum-typed bases subscript as their element.
                ColType::Enum => Ok(ColType::Enum),
                // v2.62: geo subscripts (PG19: point[i] is float8,
                // box[i]/lseg[i] are points).
                ColType::Point => Ok(ColType::Float),
                ColType::BoxGeo | ColType::Lseg => Ok(ColType::Point),
                other => Err(exec_err(
                    "42804",
                    format!("cannot subscript type {}", other.sql_name()),
                )),
            }
        }
        Expr::Slice { array, bounds } => {
            match expr_type(eng, snap, own, session, schemas, outer, ctes, array)? {
                ct @ ColType::Array(_) => {
                    for (l, u) in bounds {
                        if let Some(l) = l {
                            check_array_index_type(
                                eng, snap, own, session, schemas, outer, ctes, l,
                            )?;
                        }
                        if let Some(u) = u {
                            check_array_index_type(
                                eng, snap, own, session, schemas, outer, ctes, u,
                            )?;
                        }
                    }
                    Ok(ct)
                }
                other => Err(exec_err(
                    "42804",
                    format!("cannot subscript type {}", other.sql_name()),
                )),
            }
        }
        // v0.10: window function result types.
        Expr::Window { func, args, .. } => {
            window_result_type(eng, snap, own, session, schemas, outer, ctes, func, args)
        }
    }
}

/// v0.79: PG19 `array_subscript_transform` coerces every subscript
/// (and slice bound) to int4, raising 42804 "array subscript must
/// have type integer" when the index expression's type is not
/// integer. A NULL literal has unknown type (coercible; a NULL
/// index yields NULL at execution, like PG).
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_array_index_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
    e: &Expr,
) -> Result<(), ExecError> {
    if matches!(e, Expr::Literal(Literal::Null)) {
        return Ok(());
    }
    match expr_type(eng, snap, own, session, schemas, outer, ctes, e)? {
        ColType::SmallInt | ColType::Int | ColType::BigInt => Ok(()),
        other => Err(exec_err(
            "42804",
            format!(
                "array subscript must have type integer, not {}",
                other.sql_name()
            ),
        )),
    }
}

/// v0.10: result type of a window function.
pub(crate) fn window_result_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
    func: &WindowFunc,
    args: &[Expr],
) -> Result<ColType, ExecError> {
    match func {
        // Postgres returns bigint for the ranking functions, integer
        // for ntile.
        WindowFunc::RowNumber | WindowFunc::Rank | WindowFunc::DenseRank => Ok(ColType::BigInt),
        // v2.39: percent_rank / cume_dist return float8.
        WindowFunc::PercentRank | WindowFunc::CumeDist => Ok(ColType::Float),
        WindowFunc::Ntile => Ok(ColType::Int),
        // lag/lead/first_value/last_value/nth_value: type of the value
        // argument.
        WindowFunc::Lag
        | WindowFunc::Lead
        | WindowFunc::FirstValue
        | WindowFunc::LastValue
        | WindowFunc::NthValue => {
            let a = args
                .first()
                .ok_or_else(|| exec_err("42883", "window function requires an argument"))?;
            expr_type(eng, snap, own, session, schemas, outer, ctes, a)
        }
        WindowFunc::Agg(f) => {
            let arg = args.first();
            let arg2 = args.get(1);
            agg_result_type(eng, snap, own, session, schemas, outer, ctes, *f, arg, arg2)
        }
        // v2.59: user aggregate as window function — the result type
        // is the final function's return, else the state type.
        WindowFunc::User(n) => {
            if let Some(def) = crate::exec::find_user_agg(&eng.db, n) {
                if let Some(ff) = &def.finalfunc {
                    let base = ff.rsplit('.').next().unwrap_or(ff);
                    if let Some(defs) = eng.db.functions.get(base) {
                        if let Some(d) = defs.iter().find(|d| !d.is_procedure) {
                            if let Ok(ct) = crate::sql::coltype_by_name(&d.ret_type) {
                                return Ok(ct);
                            }
                        }
                    }
                }
                if let Ok(ct) = crate::sql::coltype_by_name(&def.stype) {
                    return Ok(ct);
                }
            }
            Ok(ColType::Text)
        }
    }
}

/// Operand type of an arithmetic operator for the description pass;
/// NULL contributes nothing.
pub(crate) fn arith_operand_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
    e: &Expr,
    op: ArithOp,
) -> Result<Option<ColType>, ExecError> {
    match e {
        Expr::Literal(Literal::Null) => Ok(None),
        Expr::Literal(lit) => Ok(Some(lit.col_type())),
        Expr::Param(n) => Err(exec_err("42P02", format!("there is no parameter ${}", n))),
        Expr::Column { .. } | Expr::ResolvedCol { .. } => Ok(Some(expr_type(
            eng, snap, own, session, schemas, outer, ctes, e,
        )?)),
        Expr::Arith {
            op: inner,
            left,
            right,
        } => {
            let ta =
                arith_operand_type(eng, snap, own, session, schemas, outer, ctes, left, *inner)?;
            let tb =
                arith_operand_type(eng, snap, own, session, schemas, outer, ctes, right, *inner)?;
            Ok(Some(combine_arith_types(*inner, ta, tb)?))
        }
        Expr::Agg { .. } | Expr::WithinGroup { .. } | Expr::ScalarSub(_) => Ok(Some(expr_type(
            eng, snap, own, session, schemas, outer, ctes, e,
        )?)),
        // v2.12: array subscript / slice operands type as their
        // element / array type via expr_type (previously they fell
        // into the boolean-predicate catch-all below and every
        // `arr[i] + 1` failed describe with a bogus boolean error).
        Expr::Subscript { .. } | Expr::Slice { .. } => Ok(Some(expr_type(
            eng, snap, own, session, schemas, outer, ctes, e,
        )?)),
        // v2.51: same catch-all trap for EXTRACT (numeric result),
        // window calls (their result type comes from
        // window_result_type), and the transparent Collate /
        // NamedArg wrappers — `2008 - extract(YEAR FROM d)` and
        // `count(*) OVER (...) + sum(x) OVER (...)` in a derived
        // table both failed describe with "boolean - integer".
        Expr::Extract { .. }
        | Expr::Window { .. }
        | Expr::Collate { .. }
        | Expr::NamedArg { .. } => Ok(Some(expr_type(
            eng, snap, own, session, schemas, outer, ctes, e,
        )?)),
        Expr::Cast { to, .. } => Ok(Some(*to)),
        Expr::Func { .. } => Ok(Some(expr_type(
            eng, snap, own, session, schemas, outer, ctes, e,
        )?)),
        Expr::Concat(..) => Ok(Some(ColType::Text)),
        // v1.82: same return-type rule as expr_type.
        // v1.83: bool family + jsonb operand propagation, as expr_type.
        Expr::JsonOp { op, left, .. } => Ok(Some(if op.returns_bool() {
            ColType::Bool
        } else if op.returns_json() {
            match expr_type(eng, snap, own, session, schemas, outer, ctes, left) {
                Ok(ColType::Jsonb) => ColType::Jsonb,
                _ => ColType::Json,
            }
        } else {
            ColType::Text
        })),
        // v0.25: `~x` result type via the shared expr_type rule.
        Expr::BitNot(_) => Ok(Some(expr_type(
            eng, snap, own, session, schemas, outer, ctes, e,
        )?)),
        // v0.53: `-x` result type via the shared expr_type rule.
        Expr::Neg(_) => Ok(Some(expr_type(
            eng, snap, own, session, schemas, outer, ctes, e,
        )?)),
        // v0.55: best-effort CASE hint = common type of the result
        // arms' hints (unknown literals skipped, conflicts ignored).
        Expr::Case { whens, else_, .. } => {
            let mut acc: Option<ColType> = None;
            let mut arms: Vec<&Expr> = Vec::with_capacity(whens.len() + 1);
            for (_, r) in whens.iter() {
                arms.push(r);
            }
            if let Some(e) = else_.as_deref() {
                arms.push(e);
            }
            for a in arms {
                if matches!(
                    a,
                    Expr::Literal(Literal::Null) | Expr::Literal(Literal::Text(_))
                ) {
                    continue;
                }
                if let Some(t) = hint_type(eng, snap, own, session, schemas, a) {
                    acc = Some(match acc {
                        Some(prev) => common_supertype("CASE", &prev, &t).unwrap_or(prev),
                        None => t,
                    });
                }
            }
            Ok(acc)
        }
        // Boolean / predicate expressions can't be arithmetic operands.
        _ => Err(exec_err(
            "42883",
            format!("operator does not exist: boolean {} integer", op.sql()),
        )),
    }
}

/// Rank in the numeric promotion lattice (v0.7):
/// smallint < integer < bigint < real < double precision < numeric.
/// v0.21: Postgres numeric promotion order — smallint < integer <
/// bigint < numeric < real < double precision — matching `NumCat`,
/// so the static result type agrees with runtime promotion
/// (float8 beats numeric).
pub(crate) fn numeric_rank(t: &ColType) -> Option<u8> {
    match t {
        ColType::SmallInt => Some(0),
        ColType::Int => Some(1),
        ColType::BigInt => Some(2),
        ColType::Numeric(..) => Some(3),
        ColType::Float4 => Some(4),
        ColType::Float => Some(5),
        _ => None,
    }
}

pub(crate) fn rank_type(rank: u8) -> ColType {
    match rank {
        0 => ColType::SmallInt,
        1 => ColType::Int,
        2 => ColType::BigInt,
        3 => ColType::Numeric(None),
        4 => ColType::Float4,
        _ => ColType::Float,
    }
}

/// Result type of `a <op> b` given operand types (None = NULL/unknown
/// side). Date arithmetic: date +/- integer-kind -> date, date - date
/// -> integer. Anything else mismatched is 42883.
pub(crate) fn combine_arith_types(
    op: ArithOp,
    a: Option<ColType>,
    b: Option<ColType>,
) -> Result<ColType, ExecError> {
    let op_err = |x: &ColType, y: &ColType| {
        exec_err(
            "42883",
            format!(
                "operator does not exist: {} {} {}",
                x.sql_name(),
                op.sql(),
                y.sql_name()
            ),
        )
    };
    match (a, b) {
        (None, None) => Ok(ColType::Int),
        (None, Some(t)) | (Some(t), None) => Ok(t),
        (Some(x), Some(y)) => {
            // Date arithmetic (v0.7): date +/- int-kind -> date,
            // date - date -> integer (days). No intervals in v0.7.
            let is_int_kind =
                |t: &ColType| matches!(t, ColType::SmallInt | ColType::Int | ColType::BigInt);
            match (&x, &y) {
                // v2.58: geometry arithmetic (geo_ops.c): point +-*/
                // point -> point; box +- point -> box (translation),
                // box */ point -> box; << / >> on geo pairs -> bool.
                (ColType::Point, ColType::Point)
                    if matches!(
                        op,
                        ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div
                    ) =>
                {
                    Ok(ColType::Point)
                }
                (ColType::BoxGeo, ColType::Point)
                    if matches!(
                        op,
                        ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div
                    ) =>
                {
                    Ok(ColType::BoxGeo)
                }
                (x, y)
                    if matches!(op, ArithOp::Shl | ArithOp::Shr)
                        && matches!(
                            x,
                            ColType::Point | ColType::BoxGeo | ColType::Circle | ColType::Polygon
                        )
                        && matches!(
                            y,
                            ColType::Point
                                | ColType::BoxGeo
                                | ColType::Circle
                                | ColType::Polygon
                                | ColType::Text
                        ) =>
                {
                    Ok(ColType::Bool)
                }
                // v1.93: PG19 varbit.c — bit & | # bit -> bit, and
                // bit << / >> int -> bit.
                (ColType::Bit, ColType::Bit)
                    if matches!(op, ArithOp::BitAnd | ArithOp::BitOr | ArithOp::BitXor) =>
                {
                    Ok(ColType::Bit)
                }
                (ColType::Bit, y)
                    if is_int_kind(y) && matches!(op, ArithOp::Shl | ArithOp::Shr) =>
                {
                    Ok(ColType::Bit)
                }
                // v1.88: range/multirange `+` (union), `*`
                // (intersection), `-` (difference). Any multirange
                // operand makes a multirange result; range - range and
                // range * range stay ranges.
                (ColType::Range(e), ColType::Range(_))
                | (ColType::Range(e), ColType::Multirange(_))
                | (ColType::Multirange(e), ColType::Range(_))
                    if matches!(op, ArithOp::Add | ArithOp::Mul | ArithOp::Sub) =>
                {
                    match (&x, &y) {
                        (ColType::Range(_), ColType::Range(_)) => Ok(ColType::Range(*e)),
                        _ => Ok(ColType::Multirange(*e)),
                    }
                }
                (ColType::Multirange(e), ColType::Multirange(_))
                    if matches!(op, ArithOp::Add | ArithOp::Mul | ArithOp::Sub) =>
                {
                    Ok(ColType::Multirange(*e))
                }
                // v2.38: jsonb `-` (delete key / element / key set).
                (ColType::Jsonb, y)
                    if op == ArithOp::Sub
                        && (matches!(y, ColType::Text | ColType::Char(_))
                            || is_int_kind(y)
                            || matches!(y, ColType::Array(_))) =>
                {
                    Ok(ColType::Jsonb)
                }
                // v1.91: `<<` / `>>` over rangeish operands are the
                // position operators (range_before / range_after and
                // the multirange cross forms), returning boolean.
                (ColType::Range(_), ColType::Range(_))
                | (ColType::Range(_), ColType::Multirange(_))
                | (ColType::Multirange(_), ColType::Range(_))
                | (ColType::Multirange(_), ColType::Multirange(_))
                    if matches!(op, ArithOp::Shl | ArithOp::Shr) =>
                {
                    Ok(ColType::Bool)
                }
                (ColType::Date, y) if is_int_kind(y) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::Date),
                    _ => Err(op_err(&x, &y)),
                },
                // `int + date` commutes; `int - date` is undefined.
                (x, ColType::Date) if is_int_kind(x) => match op {
                    ArithOp::Add => Ok(ColType::Date),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Date, ColType::Date) => match op {
                    ArithOp::Sub => Ok(ColType::Int),
                    _ => Err(op_err(&x, &y)),
                },
                // v1.86: the datetime arithmetic matrix, mirroring
                // eval_datetime_arith's result types (PG19
                // pg_operator): interval+-interval, interval */-
                // numeric, datetime +- interval (date -> timestamp!),
                // date + time/timetz, datetime - datetime -> interval,
                // time - time -> interval.
                (ColType::Interval, ColType::Interval) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::Interval),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Interval, y) if numeric_rank(y).is_some() => match op {
                    ArithOp::Mul | ArithOp::Div => Ok(ColType::Interval),
                    _ => Err(op_err(&x, &y)),
                },
                (x, ColType::Interval) if numeric_rank(x).is_some() => match op {
                    ArithOp::Mul => Ok(ColType::Interval),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Date, ColType::Interval) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::Timestamp),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Interval, ColType::Date) => match op {
                    ArithOp::Add => Ok(ColType::Timestamp),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Timestamp, ColType::Interval) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::Timestamp),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Interval, ColType::Timestamp) => match op {
                    ArithOp::Add => Ok(ColType::Timestamp),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Timestamptz, ColType::Interval) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::Timestamptz),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Interval, ColType::Timestamptz) => match op {
                    ArithOp::Add => Ok(ColType::Timestamptz),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Time, ColType::Interval) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::Time),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Interval, ColType::Time) => match op {
                    ArithOp::Add => Ok(ColType::Time),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::TimeTz, ColType::Interval) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::TimeTz),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Interval, ColType::TimeTz) => match op {
                    ArithOp::Add => Ok(ColType::TimeTz),
                    _ => Err(op_err(&x, &y)),
                },
                // v2.46: PG19 also has date - time -> timestamp
                // (time - date does not exist).
                (ColType::Date, ColType::Time) => match op {
                    ArithOp::Add | ArithOp::Sub => Ok(ColType::Timestamp),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Time, ColType::Date) => match op {
                    ArithOp::Add => Ok(ColType::Timestamp),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Date, ColType::TimeTz) | (ColType::TimeTz, ColType::Date) => match op {
                    ArithOp::Add => Ok(ColType::Timestamptz),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Timestamp, ColType::Timestamp)
                | (ColType::Timestamptz, ColType::Timestamptz)
                | (ColType::Timestamp, ColType::Timestamptz)
                | (ColType::Timestamptz, ColType::Timestamp) => match op {
                    ArithOp::Sub => Ok(ColType::Interval),
                    _ => Err(op_err(&x, &y)),
                },
                (ColType::Time, ColType::Time) | (ColType::TimeTz, ColType::TimeTz) => match op {
                    ArithOp::Sub => Ok(ColType::Interval),
                    _ => Err(op_err(&x, &y)),
                },
                // v0.21: an unknown-type (text) literal against a numeric
                // operand resolves to the numeric type, like Postgres;
                // the runtime parses the text in coerce_text_numeric.
                (x, ColType::Text) if numeric_rank(x).is_some() => Ok(*x),
                (ColType::Text, y) if numeric_rank(y).is_some() => Ok(*y),
                (x, y)
                    if matches!(
                        op,
                        ArithOp::BitAnd
                            | ArithOp::BitOr
                            | ArithOp::BitXor
                            | ArithOp::Shl
                            | ArithOp::Shr
                    ) =>
                {
                    // v0.51: bitwise operators only accept the integer
                    // kinds; the result type is the operand max kind —
                    // int2 pairs stay int2 (PG19 pg_operator.dat
                    // L4398-4410; the v0.25 int2->int4 promotion was
                    // wrong, like the arithmetic one fixed in v0.50).
                    match (numeric_rank(x), numeric_rank(y)) {
                        (Some(rx), Some(ry)) if rx <= 2 && ry <= 2 => Ok(rank_type(rx.max(ry))),
                        _ => Err(op_err(x, y)),
                    }
                }
                (x, y) => match (numeric_rank(x), numeric_rank(y)) {
                    (Some(rx), Some(ry)) => {
                        if op == ArithOp::Pow {
                            // Postgres `^`: numeric for exact inputs,
                            // float8 when either side is floating.
                            return Ok(if rx.max(ry) >= 4 {
                                ColType::Float
                            } else {
                                ColType::Numeric(None)
                            });
                        }
                        if op == ArithOp::Mod && matches!(rx.max(ry), 4 | 5) {
                            // Postgres defines % only for the exact numeric
                            // types (not real/double).
                            return Err(op_err(x, y));
                        }
                        // v0.50: int2 <op> int2 -> int2 (Postgres int2pl etc.
                        // return smallint; there is no promotion to int4).
                        Ok(rank_type(rx.max(ry)))
                    }
                    _ => Err(op_err(x, y)),
                },
            }
        }
    }
}

pub(crate) fn numeric_agg_arg(func: &str, t: &ColType) -> Result<(), ExecError> {
    match t {
        ColType::SmallInt
        | ColType::Int
        | ColType::BigInt
        | ColType::Float4
        | ColType::Float
        | ColType::Numeric(..) => Ok(()),
        _ => Err(exec_err(
            "42883",
            format!("function {}({}) does not exist", func, t.sql_name()),
        )),
    }
}

pub(crate) fn agg_result_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
    func: AggFunc,
    arg: Option<&Expr>,
    arg2: Option<&Expr>,
) -> Result<ColType, ExecError> {
    match func {
        // Postgres count() returns bigint.
        AggFunc::Count => Ok(ColType::BigInt),
        AggFunc::Avg => {
            if let Some(a) = arg {
                let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
                // v2.51: avg(interval) -> interval (PG19 interval_avg).
                if t == ColType::Interval {
                    return Ok(ColType::Interval);
                }
                numeric_agg_arg("avg", &t)?;
            }
            Ok(ColType::Float)
        }
        AggFunc::Sum => match arg {
            // Only COUNT takes `*`; the parser guarantees it.
            None => Ok(ColType::Int),
            Some(a) => {
                let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
                // v2.51: sum(interval) -> interval (PG19 interval_sum).
                if t == ColType::Interval {
                    return Ok(ColType::Interval);
                }
                numeric_agg_arg("sum", &t)?;
                // v0.76: PG19 widening — sum(smallint/int) -> bigint,
                // sum(bigint) -> numeric.
                match t {
                    ColType::SmallInt | ColType::Int => Ok(ColType::BigInt),
                    ColType::BigInt => Ok(ColType::Numeric(None)),
                    _ => Ok(t),
                }
            }
        },
        AggFunc::Min | AggFunc::Max => {
            let a = arg.expect("min/max always take an argument");
            expr_type(eng, snap, own, session, schemas, outer, ctes, a)
        }
        AggFunc::StringAgg => {
            // Delimiter should be text-ish; be permissive here (the
            // executor coerces via casts) and just require an argument.
            // v1.98: the whole string family resolves to PG's
            // string_agg(text, text) via implicit cast — varchar and
            // bpchar arguments are accepted by the executor (agg
            // evaluation coerces bpchar inputs to text), so describe
            // must accept them too.
            let a = arg.expect("string_agg always takes arguments");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            // v2.41: PG19 also has string_agg(bytea, bytea) -> bytea.
            if matches!(t, ColType::Bytea) {
                return Ok(ColType::Bytea);
            }
            if !matches!(t, ColType::Text | ColType::Varchar(_) | ColType::Char(_)) {
                return Err(exec_err(
                    "42883",
                    format!("function string_agg({}) does not exist", t.sql_name()),
                ));
            }
            let _ = arg2;
            Ok(ColType::Text)
        }
        AggFunc::BoolAnd => {
            let a = arg.expect("bool_and always takes an argument");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            if !matches!(t, ColType::Bool) {
                return Err(exec_err(
                    "42883",
                    format!("function bool_and({}) does not exist", t.sql_name()),
                ));
            }
            Ok(ColType::Bool)
        }
        // v2.41: bool_or (same bool argument discipline as bool_and).
        AggFunc::BoolOr => {
            let a = arg.expect("bool_or always takes an argument");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            if !matches!(t, ColType::Bool) {
                return Err(exec_err(
                    "42883",
                    format!("function bool_or({}) does not exist", t.sql_name()),
                ));
            }
            Ok(ColType::Bool)
        }
        // v2.41: any_value(anyelement) -> the argument type.
        AggFunc::AnyValue => {
            let a = arg.expect("any_value always takes an argument");
            expr_type(eng, snap, own, session, schemas, outer, ctes, a)
        }
        // v2.41: PG19 regression aggregates: (float8, float8) ->
        // float8, except regr_count -> int8. Numeric/int inputs ride
        // PG's implicit casts to float8.
        AggFunc::RegrCount => Ok(ColType::BigInt),
        AggFunc::RegrAvgX
        | AggFunc::RegrAvgY
        | AggFunc::RegrSxx
        | AggFunc::RegrSyy
        | AggFunc::RegrSxy
        | AggFunc::RegrSlope
        | AggFunc::RegrIntercept
        | AggFunc::RegrR2
        | AggFunc::Corr
        | AggFunc::CovarPop
        | AggFunc::CovarSamp => Ok(ColType::Float),
        // v1.93: bit_and/bit_or/bit_xor — PG19 defines them for
        // int2/int4/int8 and bit/varbit; the result type is the
        // argument type.
        AggFunc::BitAnd | AggFunc::BitOr | AggFunc::BitXor => {
            let a = arg.expect("bit_and/bit_or/bit_xor always take an argument");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            if !matches!(
                t,
                ColType::SmallInt | ColType::Int | ColType::BigInt | ColType::Bit
            ) {
                return Err(exec_err(
                    "42883",
                    format!("function {}({}) does not exist", func.name(), t.sql_name()),
                ));
            }
            Ok(t)
        }
        // v0.91: array_agg(anyelement) -> anyarray; the element type is
        // the argument's scalar element (arrays flatten, like PG).
        AggFunc::ArrayAgg => {
            let a = arg.expect("array_agg always takes an argument");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            Ok(ColType::Array(crate::storage::ArrayElem::of(&t)))
        }
        AggFunc::VarianceSamp | AggFunc::VariancePop | AggFunc::StddevSamp | AggFunc::StddevPop => {
            let a = arg.expect("variance/stddev always take an argument");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            // PG: variance(int-kind) -> numeric; variance(float) ->
            // double precision; variance(numeric) -> numeric.
            match t {
                ColType::SmallInt | ColType::Int | ColType::BigInt | ColType::Numeric(_) => {
                    Ok(ColType::Numeric(None))
                }
                ColType::Float4 | ColType::Float => Ok(ColType::Float),
                _ => Err(exec_err(
                    "42883",
                    format!("function {}({}) does not exist", func.name(), t.sql_name()),
                )),
            }
        }
        // v1.84: JSON aggregates return json/jsonb (pg_proc).
        AggFunc::JsonAgg | AggFunc::JsonObjectAgg => Ok(ColType::Json),
        AggFunc::JsonbAgg | AggFunc::JsonbObjectAgg => Ok(ColType::Jsonb),
        // v2.42: xmlagg returns xml.
        AggFunc::XmlAgg => Ok(ColType::Xml),
        // v1.90: SQL/JSON constructor aggregates — the RETURNING spec
        // rides on the value argument's __jsonagg_opt marker.
        AggFunc::JsonArrayAgg | AggFunc::JsonObjectAggSql => {
            let val_expr = if matches!(func, AggFunc::JsonObjectAggSql) {
                arg2
            } else {
                arg
            };
            match super::json::jsonagg_opt_spec(val_expr) {
                Some(spec) if !spec.is_empty() => {
                    if let Some(t) = super::json::ctor_spec_coltype(&spec) {
                        Ok(t)
                    } else if spec == "bytea" {
                        Ok(ColType::Bytea)
                    } else if spec == "jsonb" {
                        Ok(ColType::Jsonb)
                    } else if spec == "json" {
                        Ok(ColType::Json)
                    } else {
                        // Domain RETURNING type: resolve to its base.
                        super::jsontable::jt_static_leaf_type(
                            eng,
                            snap,
                            own,
                            session,
                            ColType::Composite,
                            &Some(spec),
                        )
                    }
                }
                _ => Ok(ColType::Json),
            }
        }
        // v1.88: range aggregates — range_agg(anyrange) -> the
        // multirange; range_intersect_agg mirrors its input kind.
        AggFunc::RangeAgg => {
            let a = arg.expect("range_agg always takes an argument");
            match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                ColType::Range(e) | ColType::Multirange(e) => Ok(ColType::Multirange(e)),
                t => Err(exec_err(
                    "42883",
                    format!("function range_agg({}) does not exist", t.sql_name()),
                )),
            }
        }
        AggFunc::RangeIntersectAgg => {
            let a = arg.expect("range_intersect_agg always takes an argument");
            match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                t @ (ColType::Range(_) | ColType::Multirange(_)) => Ok(t),
                t => Err(exec_err(
                    "42883",
                    format!(
                        "function range_intersect_agg({}) does not exist",
                        t.sql_name()
                    ),
                )),
            }
        }
    }
}

/// v1.30: static result type of a PG19 ordered-set aggregate
/// (WITHIN GROUP), mirroring `agg_result_type`. PG19 pg_proc
/// signatures:
/// - `percentile_cont(float8)` -> float8, `percentile_cont(float8[])`
///   -> float8[] (the interval variant is out of scope: rustgres has
///   no Interval value type)
/// - `percentile_disc(float8)` -> the sort expression's type,
///   `percentile_disc(float8[])` -> array of it
/// - `mode()` -> the sort expression's type
/// - `rank` / `dense_rank` -> bigint, `percent_rank` / `cume_dist` ->
///   double precision.
#[allow(clippy::too_many_arguments)]
pub(crate) fn within_group_result_type(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
    func: OrderedSetAgg,
    direct_args: &[Expr],
    within_order_by: &[OrderTerm],
) -> Result<ColType, ExecError> {
    // Hypothetical-set aggregates have exactly one sort term per
    // direct arg (enforced at parse time); the sort term's type is
    // the representative's type for percentile_disc / mode.
    let sort_ty = |i: usize| {
        expr_type(
            eng,
            snap,
            own,
            session,
            schemas,
            outer,
            ctes,
            &within_order_by[i].expr,
        )
    };
    match func {
        OrderedSetAgg::PercentileCont => {
            let a = direct_args
                .first()
                .expect("percentile_cont takes one direct arg");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            // PG19 coerces the fraction to float8 implicitly
            // (numeric/int literals work); the sort column must be
            // float8-able too (PG19's float8 variant; the interval
            // variant is out of scope — rustgres has no Interval).
            // Text is exempt: untyped NULL literals type as Text, and
            // all-NULL inputs must yield NULL; a real text sort value
            // fails at execution with 42883 (see percentile_cont_final).
            let st = sort_ty(0)?;
            if st != ColType::Text && !within_group_numeric(&st) {
                return Err(exec_err(
                    "42883",
                    "function percentile_cont(float8) does not exist".to_string(),
                ));
            }
            // PG19: an untyped NULL literal coerces to float8 and
            // yields NULL; any other non-numeric fraction has no such
            // signature (42883).
            let null_lit = matches!(a, Expr::Literal(Literal::Null));
            match t {
                _ if within_group_numeric(&t) || null_lit => Ok(ColType::Float),
                ColType::Array(_) => Ok(ColType::Array(crate::storage::ArrayElem::Float)),
                _ => Err(exec_err(
                    "42883",
                    format!("function percentile_cont({}) does not exist", t.sql_name()),
                )),
            }
        }
        OrderedSetAgg::PercentileDisc => {
            let a = direct_args
                .first()
                .expect("percentile_disc takes one direct arg");
            let t = expr_type(eng, snap, own, session, schemas, outer, ctes, a)?;
            let elem = sort_ty(0)?;
            // PG19: an untyped NULL literal coerces to float8 and
            // yields NULL; any other non-numeric fraction has no such
            // signature (42883).
            let null_lit = matches!(a, Expr::Literal(Literal::Null));
            match t {
                _ if within_group_numeric(&t) || null_lit => Ok(elem),
                ColType::Array(_) => Ok(ColType::Array(crate::storage::ArrayElem::of(&elem))),
                _ => Err(exec_err(
                    "42883",
                    format!("function percentile_disc({}) does not exist", t.sql_name()),
                )),
            }
        }
        OrderedSetAgg::Mode => Ok(sort_ty(0)?),
        OrderedSetAgg::Rank | OrderedSetAgg::DenseRank => Ok(ColType::BigInt),
        OrderedSetAgg::PercentRank | OrderedSetAgg::CumeDist => Ok(ColType::Float),
    }
}
