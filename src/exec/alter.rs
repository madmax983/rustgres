// v1.78 mechanical split: moved verbatim from src/exec.rs (64110-66048).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

thread_local! {
    /// v2.26: true while a DROP CONSTRAINT is being propagated from a
    /// partitioned/inheritance parent to its children. PG19's
    /// ATExecDropConstraint permits the drop on a child only when
    /// recursing (`coninhcount > 0 && !recursing` errors); the
    /// user-issued drop directly on a child carrying an inherited
    /// constraint fails with 42P16 (see
    /// `drop_constraint_is_inherited`).
    static DROP_CONSTRAINT_RECURSING: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// v2.55: true while an ALTER CONSTRAINT is being propagated
    /// from a partitioned parent to its clones. The 55000
    /// derived-from refusal in alter_alter_constraint applies only
    /// to a user-issued alter directly on the clone.
    static ALTER_CONSTRAINT_PROPAGATING: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// v2.27: true while an ADD CONSTRAINT is being propagated from a
    /// parent to a child; the added copies land non-local
    /// (PG19 conislocal = false for inherited copies).
    static ADD_CONSTRAINT_PROPAGATING: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// v2.27: true while an ADD COLUMN is being propagated from a
    /// parent to a child; the child's new column lands
    /// attribute-non-local (PG19 attislocal = false, attinhcount 1).
    static ADD_COLUMN_PROPAGATING: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// v2.69 (cluster B1): converted values for every ALTER COLUMN
    /// TYPE action of a multi-action ALTER TABLE, precomputed by
    /// exec_alter_flags against the ORIGINAL table image. PG19
    /// transforms all USING expressions against the original tupdesc
    /// and rewrites the table once, so a later action's USING must
    /// see the original values of columns an earlier action already
    /// retyped (the `another` case: f2's USING f1 * 10 reads the
    /// original int f1, not f1's new text value). Keyed by
    /// (table, column); values align with the table's rows order.
    static ALTER_TYPE_PRECOMPUTED: std::cell::RefCell<
        std::collections::HashMap<(String, String), Vec<Value>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
    /// v2.69 (cluster B5): the COLLATE clause of the ALTER COLUMN
    /// TYPE action currently executing, as (table, column, collation);
    /// consumed by alter_column_type_ext for the named table only.
    static ALTER_TYPE_COLLATE: std::cell::RefCell<Option<(String, String, String)>> =
        std::cell::RefCell::new(None);
}

/// v2.27: direct INHERITS children of `name` (plain inheritance
/// only), permanent tables plus this session's temp tables,
/// name-sorted for deterministic propagation.
pub(crate) fn direct_inheritance_children(eng: &Engine, ctx: &StmtCtx, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut names: Vec<&String> = eng.db.tables.keys().collect();
    names.sort();
    if let Some(tmps) = eng.db.temp_tables.get(&ctx.session) {
        let mut tnames: Vec<&String> = tmps.keys().collect();
        tnames.sort();
        names.extend(tnames);
    }
    for n in names {
        if n == name {
            continue;
        }
        if let Some(t) = eng.db.find_table(n, ctx.snap, &ctx.all_xids, ctx.session) {
            if t.inherits.iter().any(|p| p == name) {
                out.push(n.clone());
            }
        }
    }
    out
}

/// v2.27: every direct child of `name` — partition children (from the
/// parent's child list) plus plain-inheritance children, deduped.
pub(crate) fn all_direct_children(eng: &Engine, ctx: &StmtCtx, name: &str) -> Vec<String> {
    let mut out: Vec<String> = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .and_then(|t| t.partition.as_ref())
        .map(|p| p.children.clone())
        .unwrap_or_default();
    for c in direct_inheritance_children(eng, ctx, name) {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// v2.27: PG19's synthesized not-null constraint name for a column
/// with no named NotNull CheckDef: `<table>_<column>_not_null`
/// (bare table name).
pub(crate) fn synth_nn_name(table: &str, col: &str) -> String {
    let bare = table.rsplit('.').next().unwrap_or(table);
    format!("{}_{}_not_null", bare, col)
}

/// v2.27: resolve a DROP CONSTRAINT target name on table `t` to its
/// locality reference. Stored constraints match by name (CHECK /
/// UNIQUE / PK / FK); a not-null column with no named record also
/// resolves through its synthesized pg_constraint name.
pub(crate) fn resolve_drop_ref(t: &Table, con: &str) -> Option<super::locality::ConRef> {
    use super::locality::ConRef;
    if let Some(c) = t.checks.iter().find(|c| c.name == con) {
        return Some(ConRef::of_check(c));
    }
    if let Some(u) = t.uniques.iter().find(|u| u.name == con) {
        return Some(ConRef::Unique(u.cols.clone()));
    }
    if let Some(p) = t.pkey.as_ref().filter(|p| p.name == con) {
        return Some(ConRef::PKey(p.cols.clone()));
    }
    if let Some(f) = t.fks.iter().find(|f| f.name == con) {
        return Some(ConRef::Fk(f.cols.clone(), f.ref_table.clone()));
    }
    None
}

/// v2.27: like `resolve_drop_ref`, but also resolves the synthesized
/// not-null name of a flag-only not-null column (the name PG19's
/// pg_constraint row carries, hence the name DROP CONSTRAINT
/// accepts). The table name is needed to build the synthesized name.
pub(crate) fn resolve_drop_ref_named(
    t: &Table,
    table: &str,
    con: &str,
) -> Option<super::locality::ConRef> {
    if let Some(r) = resolve_drop_ref(t, con) {
        return Some(r);
    }
    for (i, (col, _)) in t.columns.iter().enumerate() {
        if !t.not_null.get(i).copied().unwrap_or(false) {
            continue;
        }
        let covered = t.checks.iter().any(|c| {
            c.kind == crate::sql::CheckKind::NotNull
                && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col.as_str())
        });
        if !covered && synth_nn_name(table, col) == con {
            return Some(super::locality::ConRef::NotNull(col.clone()));
        }
    }
    None
}

/// v2.27: mark child table `child`'s copy of constraint `r` local
/// (PG19: an ONLY parent drop, DETACH, or NO INHERIT localizes the
/// surviving copies whose inhcount reached 0).
pub(crate) fn localize_constraint(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    child: &str,
    r: &super::locality::ConRef,
) -> Result<(), ExecError> {
    use super::locality::ConRef;
    let t = eng
        .db
        .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", child)))?
        .clone();
    let mut next = t.clone();
    match r {
        ConRef::Check(n) => {
            for c in next.checks.iter_mut() {
                if c.kind == crate::sql::CheckKind::Check && &c.name == n {
                    c.is_local = true;
                }
            }
        }
        ConRef::NotNull(col) => {
            if let Some(i) = next.column_index(col) {
                next.set_nn_local(i, true);
            }
            for c in next.checks.iter_mut() {
                if c.kind == crate::sql::CheckKind::NotNull
                    && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col.as_str())
                {
                    c.is_local = true;
                }
            }
        }
        ConRef::Unique(cols) => {
            for u in next.uniques.iter_mut() {
                if &u.cols == cols {
                    u.is_local = true;
                }
            }
        }
        ConRef::PKey(cols) => {
            if let Some(p) = next.pkey.as_mut() {
                if &p.cols == cols {
                    p.is_local = true;
                }
            }
        }
        ConRef::Fk(cols, rt) => {
            for f in next.fks.iter_mut() {
                if &f.cols == cols && &f.ref_table == rt {
                    f.is_local = true;
                }
            }
        }
        ConRef::Excl(_) => {
            // v2.44: exclusion constraints are always local already.
        }
    }
    alter_swap(eng, ctx, child, None, next, None)?;
    Ok(())
}

/// v0.37: ALTER TABLE name ALTER COLUMN col SET STORAGE mode.
/// Follows PG's `ATExecSetStorage`: the mode name is case-insensitive;
/// invalid names are 22023; non-toastable types may only use PLAIN
/// (anything else is 0A000); `default` restores the type default.
pub(crate) fn alter_set_storage(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    column: &str,
    mode: &str,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let col_idx = t
        .columns
        .iter()
        .position(|(n, _)| n == column)
        .ok_or_else(|| {
            exec_err(
                "42703",
                format!(
                    "column \"{}\" of relation \"{}\" does not exist",
                    column, name
                ),
            )
        })?;
    let col_type = t.columns[col_idx].1.clone();
    let storage = toast_storage::parse(mode, col_type.default_toast_storage())
        .ok_or_else(|| exec_err("22023", format!("invalid storage type \"{}\"", mode)))?;
    if storage != toast_storage::PLAIN && !col_type.is_toastable() {
        return Err(exec_err(
            "0A000",
            // PG19 tablecmds.c GetAttributeStorage: "column data type %s
            // can only have storage PLAIN".
            format!(
                "column data type {} can only have storage PLAIN",
                col_type.sql_name(),
            ),
        ));
    }
    let mut next = t;
    next.col_storage[col_idx] = storage;
    // v2.69 (cluster B4): PG19's ATExecSetStorage creates the toast
    // table when the new strategy makes one necessary and none
    // exists yet (the test_storage SET STORAGE DEFAULT re-add).
    if storage != toast_storage::PLAIN && next.toast_relid == 0 {
        ensure_toast_table_eager(eng, ctx, name, &mut next);
    }
    // v0.37: creating the toast table itself is lazy (on first toast);
    // SET STORAGE only records the strategy, like PG.
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v0.41: validate one column's `COMPRESSION` option, following PG19's
/// `GetAttributeCompression`: absent or `default` = no explicit method
/// (`None`); an explicit method on a non-toastable type is 0A000 (PG
/// checks toastability *before* the method name); an unknown method is
/// 22023.
pub(crate) fn parse_column_compression(
    col_type: &ColType,
    mode: Option<&str>,
) -> Result<Option<crate::storage::ToastCompression>, ExecError> {
    let mode = match mode {
        None => return Ok(None),
        Some(m) => m,
    };
    if mode.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    if !col_type.is_toastable() {
        return Err(exec_err(
            "0A000",
            format!(
                "column data type {} does not support compression",
                col_type.sql_name(),
            ),
        ));
    }
    crate::storage::ToastCompression::from_name(mode)
        .map(Some)
        .ok_or_else(|| exec_err("22023", format!("invalid compression method \"{}\"", mode)))
}

/// v0.41: ALTER TABLE name ALTER COLUMN col SET COMPRESSION method.
/// Follows PG19's `ATExecSetCompression` / `GetAttributeCompression`:
/// `default` clears the explicit method (resolves to the session GUC at
/// write time); an explicit method on a non-toastable type is 0A000;
/// an unknown method is 22023. Like PG, this only records metadata for
/// future writes — existing values are not rewritten.
pub(crate) fn alter_set_compression(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    column: &str,
    mode: &str,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let col_idx = t
        .columns
        .iter()
        .position(|(n, _)| n == column)
        .ok_or_else(|| {
            exec_err(
                "42703",
                format!(
                    "column \"{}\" of relation \"{}\" does not exist",
                    column, name
                ),
            )
        })?;
    let col_type = t.columns[col_idx].1.clone();
    // PG's GetAttributeCompression: default = no explicit method,
    // 0A000 on non-toastable types, 22023 on unknown methods.
    let method = parse_column_compression(&col_type, Some(mode))?;
    let mut next = t;
    // `col_compression` parallels `columns`; grow defensively if an
    // older code path left it short.
    if next.col_compression.len() < next.columns.len() {
        next.col_compression.resize(next.columns.len(), None);
    }
    next.col_compression[col_idx] = method;
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v0.37: ALTER TABLE name SET (opt = val, ...). Only
/// `toast_tuple_target` is supported (range 128..=8160, like PG's
/// reloption); anything else is 22023 ("unrecognized parameter").
/// v0.64: `parallel_workers` is also accepted (PG19 reloption, >= 0);
/// it is a planner hint and a no-op here, but accepting it keeps
/// regression tests' transactions alive.
/// v1.96: PG19 relation reloption kinds (reloptions.c
/// reloption_name_table kinds): "bool" / "int" / "real". Covers the
/// autovacuum family, fillfactor, vacuum_truncate and friends; the
/// toast.* spellings fold to the same kinds.
pub(crate) fn pg_reloption_kind(opt: &str) -> Option<&'static str> {
    let base = opt
        .strip_prefix("toast.")
        .unwrap_or(opt)
        .to_ascii_lowercase();
    Some(match base.as_str() {
        "autovacuum_enabled" | "user_catalog_table" | "security_barrier" | "security_invoker" => {
            "bool"
        }
        // v2.71: PG19 vacuum_truncate is RELOPT_TYPE_TERNARY and
        // vacuum_index_cleanup is RELOPT_TYPE_ENUM (on/off/auto).
        "vacuum_truncate" => "ternary",
        "vacuum_index_cleanup" => "enum",
        "autovacuum_vacuum_threshold"
        | "autovacuum_vacuum_insert_threshold"
        | "autovacuum_vacuum_max_threshold"
        | "autovacuum_analyze_threshold"
        | "autovacuum_vacuum_cost_limit"
        | "autovacuum_freeze_min_age"
        | "autovacuum_freeze_max_age"
        | "autovacuum_freeze_table_age"
        | "autovacuum_multixact_freeze_min_age"
        | "autovacuum_multixact_freeze_max_age"
        | "autovacuum_multixact_freeze_table_age"
        | "autovacuum_parallel_workers"
        | "log_autovacuum_min_duration"
        | "log_autoanalyze_min_duration"
        | "parallel_workers"
        | "toast_tuple_target"
        | "fillfactor" => "int",
        "autovacuum_vacuum_scale_factor"
        | "autovacuum_vacuum_insert_scale_factor"
        | "autovacuum_analyze_scale_factor"
        | "autovacuum_vacuum_cost_delay"
        | "vacuum_max_eager_freeze_failure_rate" => "real",
        _ => return None,
    })
}

/// v1.96: PG19 boolean spellings for reloptions/GUCs.
pub(crate) fn parse_reloption_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

/// v2.71: PG19 reloptions.c bounds for the int/real reloptions
/// (min, max), keyed by base (toast-stripped) name.
pub(crate) fn pg_reloption_range(opt: &str) -> Option<(f64, f64)> {
    let base = opt
        .strip_prefix("toast.")
        .unwrap_or(opt)
        .to_ascii_lowercase();
    Some(match base.as_str() {
        "fillfactor" => (10.0, 100.0),
        "autovacuum_vacuum_scale_factor"
        | "autovacuum_analyze_scale_factor"
        | "autovacuum_vacuum_insert_scale_factor" => (0.0, 100.0),
        "autovacuum_vacuum_cost_delay" => (0.0, 100.0),
        "vacuum_max_eager_freeze_failure_rate" => (0.0, 1.0),
        "autovacuum_freeze_min_age" | "autovacuum_multixact_freeze_min_age" => {
            (0.0, 1_000_000_000.0)
        }
        "autovacuum_freeze_max_age"
        | "autovacuum_multixact_freeze_max_age"
        | "autovacuum_freeze_table_age"
        | "autovacuum_multixact_freeze_table_age" => (0.0, 2_000_000_000.0),
        "autovacuum_vacuum_cost_limit" => (-1.0, 10_000.0),
        "autovacuum_vacuum_max_threshold" => (-1.0, 2_147_483_647.0),
        "toast_tuple_target" => (
            crate::storage::toast_consts::TOAST_TUPLE_TARGET_MIN as f64,
            crate::storage::toast_consts::TOAST_TUPLE_TARGET_MAIN as f64,
        ),
        "parallel_workers" => (0.0, 1024.0),
        "autovacuum_parallel_workers" => (-1.0, 2_147_483_647.0),
        "log_autovacuum_min_duration" | "log_autoanalyze_min_duration" => (-1.0, 2_147_483_647.0),
        "gin_pending_list_limit" => (0.0, 2_147_483_647.0),
        "pages_per_range" => (1.0, 2_147_483_647.0),
        _ => (0.0, 2_147_483_647.0),
    })
}

/// v2.71: full PG19 parseRelOptionsInternal validation of a
/// reloption list, returning the normalized list to store: a bare
/// (value-less) name takes the value "true" before validation
/// (PG19 gram/DefElem semantics), names keep their written
/// (lower-cased) form, values keep their written text. Errors are
/// 22023 with PG19's messages. `for_index` selects the index
/// namespace/kind set (no toast.* namespace; the GiST/GIN/BRIN
/// extras are index-only).
pub(crate) fn validate_reloption_list(
    options: &[(String, String)],
    for_index: bool,
) -> Result<Vec<(String, String)>, ExecError> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (name, raw_val) in options {
        let lname = name.to_ascii_lowercase();
        if out.iter().any(|(n, _)| n.eq_ignore_ascii_case(&lname)) {
            return Err(exec_err(
                "22023",
                format!("parameter \"{}\" specified more than once", lname),
            ));
        }
        let (ns, base) = match lname.split_once('.') {
            Some((ns, rest)) => (Some(ns), rest),
            None => (None, lname.as_str()),
        };
        if let Some(ns) = ns {
            if for_index || ns != "toast" {
                return Err(exec_err(
                    "22023",
                    format!("unrecognized parameter namespace \"{}\"", ns),
                ));
            }
        }
        let kind = pg_reloption_kind(&lname).or(if for_index {
            match base {
                "fastupdate" | "deduplicate_items" | "autosummarize" => Some("bool"),
                "gin_pending_list_limit" | "pages_per_range" => Some("int"),
                "buffering" => Some("enum"),
                _ => None,
            }
        } else {
            None
        });
        let Some(kind) = kind else {
            return Err(exec_err(
                "22023",
                format!("unrecognized parameter \"{}\"", lname),
            ));
        };
        // PG19: a name-only option is validated (and stored) with
        // the value "true".
        let val = if raw_val.is_empty() {
            "true"
        } else {
            raw_val.as_str()
        };
        match kind {
            "bool" => {
                if parse_reloption_bool(val).is_none() {
                    return Err(exec_err(
                        "22023",
                        format!("invalid value for boolean option \"{}\": {}", lname, val),
                    ));
                }
            }
            "ternary" => {
                let lv = val.to_ascii_lowercase();
                let ok = parse_reloption_bool(&lv).is_some()
                    || ["true", "false", "on", "off"]
                        .iter()
                        .any(|w| !lv.is_empty() && w.starts_with(&lv));
                if !ok {
                    return Err(exec_err(
                        "22023",
                        format!("invalid value for ternary option \"{}\": {}", lname, val),
                    ));
                }
            }
            "enum" => {
                if parse_reloption_bool(val).is_none() && !val.eq_ignore_ascii_case("auto") {
                    return Err(exec_err(
                        "22023",
                        format!("invalid value for enum option \"{}\": {}", lname, val),
                    ));
                }
            }
            "int" => match val.parse::<i64>() {
                Ok(n) => {
                    let (lo, hi) = pg_reloption_range(&lname).unwrap_or((0.0, 2_147_483_647.0));
                    if (n as f64) < lo || (n as f64) > hi {
                        // toast_tuple_target keeps the engine's
                        // long-standing bounds message (pinned by
                        // protocol_test37 B3).
                        if lname == "toast_tuple_target" {
                            return Err(exec_err(
                                "22023",
                                format!(
                                    "value {} out of bounds for \"toast_tuple_target\" (128..={})",
                                    val,
                                    crate::storage::toast_consts::TOAST_TUPLE_TARGET_MAIN
                                ),
                            ));
                        }
                        return Err(exec_err(
                            "22023",
                            format!("value {} out of bounds for option \"{}\"", val, lname),
                        ));
                    }
                }
                Err(_) => {
                    if val.parse::<f64>().is_ok() {
                        return Err(exec_err(
                            "22023",
                            format!("value {} out of bounds for option \"{}\"", val, lname),
                        ));
                    }
                    return Err(exec_err(
                        "22023",
                        format!("invalid value for integer option \"{}\": {}", lname, val),
                    ));
                }
            },
            _ => {
                // "real"
                match val.parse::<f64>() {
                    Ok(n) => {
                        let (lo, hi) = pg_reloption_range(&lname).unwrap_or((0.0, 2_147_483_647.0));
                        if n < lo || n > hi {
                            return Err(exec_err(
                                "22023",
                                format!("value {} out of bounds for option \"{}\"", val, lname),
                            ));
                        }
                    }
                    Err(_) => {
                        return Err(exec_err(
                            "22023",
                            format!(
                                "invalid value for floating point option \"{}\": {}",
                                lname, val
                            ),
                        ));
                    }
                }
            }
        }
        out.push((lname, val.to_string()));
    }
    Ok(out)
}

/// v2.71: PG19 transformRelOptions' acceptOidsOff filter, applied
/// on the CREATE TABLE path only (PG19 passes acceptOidsOff = true
/// for DefineRelation, false for ALTER and CREATE INDEX): a
/// NULL-namespace `oids` option is silently dropped when false and
/// errors 0A000 when true. The value follows defGetBoolean: bare
/// means true, 0/1 and true/false/on/off (case-insensitive) are
/// accepted, anything else is a 42601. The option is never stored.
pub(crate) fn filter_oids_option(
    options: &[(String, String)],
) -> Result<Vec<(String, String)>, ExecError> {
    let mut out = Vec::with_capacity(options.len());
    for (name, val) in options {
        if name.eq_ignore_ascii_case("oids") {
            let lv = val.to_ascii_lowercase();
            let b = if val.is_empty() || lv == "true" || lv == "on" || lv == "1" {
                true
            } else if lv == "false" || lv == "off" || lv == "0" {
                false
            } else {
                return Err(exec_err(
                    "42601",
                    "oids requires a Boolean value".to_string(),
                ));
            };
            if b {
                return Err(exec_err(
                    "0A000",
                    "tables declared WITH OIDS are not supported".to_string(),
                ));
            }
            continue;
        }
        out.push((name.clone(), val.clone()));
    }
    Ok(out)
}

/// v2.71: CREATE TABLE reloption validation = the acceptOidsOff
/// filter, then full PG19 validation of what remains.
pub(crate) fn validate_create_reloption_list(
    options: &[(String, String)],
) -> Result<Vec<(String, String)>, ExecError> {
    let filtered = filter_oids_option(options)?;
    validate_reloption_list(&filtered, false)
}

/// v2.71: PG19 transformRelOptions for one namespace partition:
/// old options not mentioned survive in old order, then the new
/// options land in specification order.
fn transform_reloption_partition(
    old: &[(String, String)],
    new: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = old
        .iter()
        .filter(|(n, _)| !new.iter().any(|(nn, _)| nn.eq_ignore_ascii_case(n)))
        .cloned()
        .collect();
    out.extend(new.iter().cloned());
    out
}

/// v2.71: apply an ALTER ... SET list to the stored reloptions of
/// `key` (heap and toast namespaces transform independently, as in
/// PG19 — the toast options render on the toast relation's row).
pub(crate) fn apply_set_rel_reloptions(
    db: &mut crate::storage::Database,
    key: &str,
    normalized: &[(String, String)],
) {
    let old = db.rel_reloptions.get(key).cloned().unwrap_or_default();
    let (old_heap, old_toast): (Vec<_>, Vec<_>) =
        old.into_iter().partition(|(n, _)| !n.starts_with("toast."));
    let (new_heap, new_toast): (Vec<_>, Vec<_>) = normalized
        .iter()
        .cloned()
        .partition(|(n, _)| !n.starts_with("toast."));
    let mut merged = Vec::new();
    if !new_heap.is_empty() || !old_heap.is_empty() {
        merged.extend(transform_reloption_partition(&old_heap, &new_heap));
    }
    if !new_toast.is_empty() || !old_toast.is_empty() {
        merged.extend(transform_reloption_partition(&old_toast, &new_toast));
    }
    if merged.is_empty() {
        db.rel_reloptions.remove(key);
    } else {
        db.rel_reloptions.insert(key.to_string(), merged);
    }
}

/// v2.71: apply an ALTER ... RESET list: named options are removed
/// (per namespace). A name that is neither a known reloption nor
/// present in the stored list is 22023 (PG19 RESET of an unknown
/// option errors; RESET of a stored-but-unknown option — the
/// catalog-hack case — succeeds).
pub(crate) fn apply_reset_rel_reloptions(
    db: &mut crate::storage::Database,
    key: &str,
    names: &[String],
) -> Result<(), ExecError> {
    let stored = db.rel_reloptions.get(key).cloned().unwrap_or_default();
    for name in names {
        let lname = name.to_ascii_lowercase();
        let present = stored.iter().any(|(n, _)| n.eq_ignore_ascii_case(&lname));
        if !present
            && pg_reloption_kind(&lname).is_none()
            && !lname.eq_ignore_ascii_case("parallel_workers")
        {
            return Err(exec_err(
                "22023",
                format!("unrecognized parameter \"{}\"", lname),
            ));
        }
    }
    if stored.is_empty() {
        return Ok(());
    }
    let kept: Vec<(String, String)> = stored
        .into_iter()
        .filter(|(n, _)| !names.iter().any(|rn| rn.eq_ignore_ascii_case(n)))
        .collect();
    if kept.is_empty() {
        db.rel_reloptions.remove(key);
    } else {
        db.rel_reloptions.insert(key.to_string(), kept);
    }
    Ok(())
}

/// v2.71: record a CREATE-time reloption list (already validated
/// and normalized) for `key`, replacing any previous entry.
pub(crate) fn record_create_rel_reloptions(
    db: &mut crate::storage::Database,
    key: &str,
    normalized: &[(String, String)],
) {
    if normalized.is_empty() {
        db.rel_reloptions.remove(key);
    } else {
        db.rel_reloptions
            .insert(key.to_string(), normalized.to_vec());
    }
}

pub(crate) fn alter_set_reloptions(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    options: &[(String, String)],
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    // v1.96 finishing pass: PG19 forbids storage parameters on a
    // partitioned table (its leaf partitions carry their own).
    if t.partition
        .as_ref()
        .map(|p| p.is_partitioned)
        .unwrap_or(false)
    {
        return Err(exec_err(
            "0A000",
            "cannot specify storage parameters for a partitioned table".to_string(),
        ));
    }
    // v2.71: full PG19 validation (kinds, ranges, duplicates,
    // namespaces, bare-name = true) with the normalized list kept
    // for storage in pg_class.reloptions.
    let normalized = validate_reloption_list(options, false)?;
    let mut next = t;
    for (opt, val) in &normalized {
        if opt.eq_ignore_ascii_case("toast_tuple_target") {
            // Validated as an int in 128..=8160 above.
            next.toast_target = val.parse::<u32>().unwrap_or(next.toast_target);
        }
    }
    // v2.71: fillfactor also drives the Table field (v1.41).
    for (opt, val) in &normalized {
        if opt.eq_ignore_ascii_case("fillfactor") {
            if let Ok(n) = val.parse::<u8>() {
                next.fillfactor = n;
            }
        }
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    let key = eng
        .db
        .resolve_table_key(name, ctx.snap, &ctx.all_xids)
        .unwrap_or_else(|| name.to_string());
    apply_set_rel_reloptions(&mut eng.db, &key, &normalized);
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

pub(crate) fn eval_sequence_func(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    read_only: bool,
    name: &str,
    vals: &[Value],
) -> Result<Value, ExecError> {
    let seq_name = |v: &Value| -> Result<String, ExecError> {
        match v {
            Value::Text(s) => Ok(s.to_string()),
            // regclass input: Postgres accepts nextval('seq').
            _ => Err(exec_err(
                "42883",
                format!("function {}: sequence name must be text", name),
            )),
        }
    };
    match name {
        "nextval" => {
            // v0.17: advancing a sequence is a write — blocked read-only.
            if read_only {
                return Err(exec_err(
                    "25006",
                    "cannot execute nextval() in a read-only transaction".to_string(),
                ));
            }
            let s = seq_name(&vals[0])?;
            Ok(Value::BigInt(seq_nextval(
                eng, snap, own, session, role, &s,
            )?))
        }
        "currval" => {
            let s = seq_name(&vals[0])?;
            Ok(Value::BigInt(seq_currval(
                eng, snap, own, session, role, &s,
            )?))
        }
        "lastval" => Ok(Value::BigInt(seq_lastval(eng, session)?)),
        "setval" => {
            // v0.17: like nextval, setting a sequence is a write.
            if read_only {
                return Err(exec_err(
                    "25006",
                    "cannot execute setval() in a read-only transaction".to_string(),
                ));
            }
            let s = seq_name(&vals[0])?;
            let v = match vals[1] {
                Value::Int(i) => i as i64,
                Value::BigInt(i) => i,
                Value::SmallInt(i) => i as i64,
                _ => {
                    return Err(exec_err(
                        "42883",
                        "setval: value must be an integer".to_string(),
                    ));
                }
            };
            let is_called = match vals.get(2) {
                None => true,
                Some(Value::Bool(b)) => *b,
                _ => {
                    return Err(exec_err(
                        "42883",
                        "setval: is_called must be boolean".to_string(),
                    ));
                }
            };
            Ok(Value::BigInt(seq_setval(
                eng, snap, own, session, role, &s, v, is_called,
            )?))
        }
        _ => unreachable!(),
    }
}

// ============================================================================
// v0.9: ALTER TABLE.
// ============================================================================

/// Swap in an altered table version: mark the live version dropped by us,
/// push the new one, and log WriteOp::AlterTable for undo/WAL.
/// `new_rows`: Some for ADD/DROP COLUMN (rows rewritten with new ids, WAL-
/// logged as InsertRow); None for pure-metadata alters (rows move over).
/// v0.77: temp-table counterpart of [`alter_swap`]. Temp tables are
/// single-version and session-local, so there is no catalog version to
/// retire: the previous `Table` is cloned for the undo op and the new
/// one takes its place in `temp_tables[session]` (under the new name
/// when renamed). Row-rewriting ALTERs log `InsertRow` ops for the
/// fresh row ids exactly like the permanent path; their undos run
/// before this op's (newest-first) and are temp-aware
/// (`remove_own_version` searches temp tables too).
pub(crate) fn alter_swap_temp(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    renamed_to: Option<String>,
    mut next: Table,
    new_rows: Option<Vec<RowVersion>>,
) -> Result<(), ExecError> {
    let prev = eng
        .db
        .temp_tables
        .get(&ctx.session)
        .and_then(|m| m.get(name))
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    // v0.37/v0.41 (mirrored): the per-column TOAST storage and
    // COMPRESSION metadata must stay parallel to `columns`.
    debug_assert_eq!(
        next.col_storage.len(),
        next.columns.len(),
        "col_storage out of sync with columns in ALTER TABLE {}",
        name
    );
    debug_assert_eq!(
        next.col_compression.len(),
        next.columns.len(),
        "col_compression out of sync with columns in ALTER TABLE {}",
        name
    );
    let mut log_ids = Vec::new();
    if let Some(rows) = new_rows {
        log_ids.extend(rows.iter().map(|r| r.id));
        next.rows = rows;
        // v0.9: the row ids changed — rebuild the id->position index.
        next.rebuild_row_index();
    }
    let target = renamed_to.clone().unwrap_or_else(|| name.to_string());
    let tmps = eng.db.temp_tables.entry(ctx.session).or_default();
    if renamed_to.is_some() {
        tmps.remove(name);
    }
    tmps.insert(target.clone(), next);
    ctx.writes.push(WriteOp::AlterTempTable {
        session: ctx.session,
        name: name.to_string(),
        prev,
        renamed_to,
    });
    for id in log_ids {
        ctx.writes.push(WriteOp::InsertRow {
            table: target.clone(),
            row_id: id,
        });
    }
    Ok(())
}

pub(crate) fn alter_swap(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    renamed_to: Option<String>,
    mut next: Table,
    new_rows: Option<Vec<RowVersion>>,
) -> Result<(), ExecError> {
    // v0.77: temp tables live in `Database::temp_tables[session]`, not
    // the versioned catalog — swap them in place with a temp undo op
    // instead of minting a catalog version.
    if eng.db.is_temp_table(ctx.session, name) {
        return alter_swap_temp(eng, ctx, name, renamed_to, next, new_rows);
    }
    let prev = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    // v0.37: the per-column TOAST storage must stay parallel to
    // `columns` across every ALTER shape change.
    debug_assert_eq!(
        next.col_storage.len(),
        next.columns.len(),
        "col_storage out of sync with columns in ALTER TABLE {}",
        name
    );
    // v0.41: same for the per-column COMPRESSION metadata.
    debug_assert_eq!(
        next.col_compression.len(),
        next.columns.len(),
        "col_compression out of sync with columns in ALTER TABLE {}",
        name
    );
    next.created_xmin = ctx.own;
    next.dropped_xmax = 0;
    let rewrite = new_rows.is_some();
    let mut log_ids = Vec::new();
    if let Some(rows) = new_rows {
        log_ids.extend(rows.iter().map(|r| r.id));
        next.rows = rows;
        // v0.9: the row ids changed — rebuild the id->position index.
        next.rebuild_row_index();
    }
    // v2.36: resolve the storage key — a table whose schema was
    // set by attribution (ALTER ... SET SCHEMA on an unqualified
    // name) lives under its bare key while callers spell it
    // qualified; indexing `tables` by the raw spelling panicked.
    // v2.55 finisher: resolve VISIBILITY-AWARE (resolve_table_key),
    // not table_storage_key — the latter prefers any contains_key
    // hit, so a dropped-only entry under an earlier candidate (a
    // bare key left by a dropped earlier incarnation) shadows the
    // live key find_table just resolved, and the version search
    // below panicked "visible above" (GRANT ALL ON ALL TABLES IN
    // SCHEMA iterating raw keys hit exactly this).
    let key = eng
        .db
        .resolve_table_key(name, ctx.snap, &ctx.all_xids)
        .unwrap_or_else(|| eng.db.table_storage_key(name));
    let target = renamed_to.clone().unwrap_or_else(|| key.clone());
    if renamed_to.is_some() {
        // v2.36: the obj_schema attribution is keyed by bare table
        // name — a rename must move it, or schema-qualified
        // references to the new name stop resolving (the
        // SET SCHEMA + RENAME TO sequence in foreign_data).
        let old_base = key.rsplit('.').next().unwrap_or(&key).to_string();
        let new_base = target.rsplit('.').next().unwrap_or(&target).to_string();
        if old_base != new_base && eng.db.obj_schema.contains_key(&old_base) {
            let prev = eng.db.obj_schema.clone();
            if let Some(s) = eng.db.obj_schema.remove(&old_base) {
                eng.db.obj_schema.insert(new_base, s);
            }
            ctx.writes.push(WriteOp::ObjSchemaSet { prev });
        }
        let mut versions = eng.db.tables.remove(&key).unwrap_or_default();
        {
            let old_live = versions
                .iter_mut()
                .find(|t| crate::storage::table_visible(t, ctx.snap, &ctx.all_xids))
                .expect("visible above");
            old_live.dropped_xmax = ctx.own;
            if !rewrite {
                next.rows = std::mem::take(&mut old_live.rows);
                // v0.9: the old version's rows were moved; its index is stale.
                old_live.rebuild_row_index();
                // v0.9: next got the old rows (same ids/order); its cloned
                // index is still valid, but rebuild to be safe.
                next.rebuild_row_index();
            }
        }
        versions.push(next);
        eng.db.tables.insert(target.clone(), versions);
    } else {
        let versions = eng.db.tables.get_mut(&key).expect("visible above");
        let old_live = versions
            .iter_mut()
            .find(|t| crate::storage::table_visible(t, ctx.snap, &ctx.all_xids))
            .expect("visible above");
        old_live.dropped_xmax = ctx.own;
        if !rewrite {
            next.rows = std::mem::take(&mut old_live.rows);
            // v0.9: the old version's rows were moved; its index is stale.
            old_live.rebuild_row_index();
            // v0.9: next got the old rows (same ids/order); its cloned
            // index is still valid, but rebuild to be safe.
            next.rebuild_row_index();
        }
        versions.push(next);
    }
    // v2.55 fix round: record the resolved storage key, not the
    // as-written spelling — undo and the WAL converter index
    // `tables` by this name, and for a table stored under a
    // schema-qualified key the raw spelling misses, so a ROLLBACK
    // of CREATE+ALTER in one txn resurrected the table under the
    // wrong key (fast_default's BEGIN/CREATE t/ALTER t/ROLLBACK).
    ctx.writes.push(WriteOp::AlterTable {
        name: key,
        prev,
        renamed_to,
        rewrite_rows: rewrite,
    });
    for id in log_ids {
        ctx.writes.push(WriteOp::InsertRow {
            table: target.clone(),
            row_id: id,
        });
    }
    Ok(())
}

/// Rename column references inside a CHECK/DEFAULT expression (for
/// ALTER TABLE ... RENAME COLUMN). Constraint expressions are simple
/// (no subqueries/aggregates), so a shallow walk suffices.
pub(crate) fn rename_col_in_expr(e: &mut Expr, old: &str, new: &str) {
    match e {
        // v0.95: named args are transparent to inspection.
        Expr::NamedArg { expr, .. } => rename_col_in_expr(expr, old, new),
        // v2.21: collation wrappers are transparent to renaming.
        Expr::Collate { expr, .. } | Expr::CollationFor { expr } => {
            rename_col_in_expr(expr, old, new)
        }
        // v2.47: a cursor name is not a column reference.
        Expr::CurrentOf(_) => {}
        Expr::Column { table, name } => {
            if table.is_none() && name == old {
                *name = new.to_string();
            }
        }
        // v0.73: a whole-row qualifier names a range, not a column.
        Expr::WholeRow { .. } => {}
        Expr::Arith { left, right, .. } => {
            rename_col_in_expr(left, old, new);
            rename_col_in_expr(right, old, new);
        }
        Expr::Cast { expr, .. } => rename_col_in_expr(expr, old, new),
        // v0.81: named casts, row constructors and field accesses
        // recurse into their operand(s), mutating in place.
        Expr::CastNamed { expr, .. } | Expr::FieldAccess { expr, .. } => {
            rename_col_in_expr(expr, old, new)
        }
        // v1.86: AT TIME ZONE.
        Expr::AtTimeZone { expr, zone } => {
            rename_col_in_expr(expr, old, new);
            if let Some(z) = zone {
                rename_col_in_expr(z, old, new);
            }
        }
        Expr::Row(elems) => {
            for e in elems {
                rename_col_in_expr(e, old, new);
            }
        }
        Expr::Concat(a, b)
        | Expr::JsonOp {
            left: a, right: b, ..
        }
        | Expr::And(a, b)
        | Expr::Or(a, b) => {
            rename_col_in_expr(a, old, new);
            rename_col_in_expr(b, old, new);
        }
        // v0.79: array expressions recurse into their operands.
        Expr::ArrayCtor { elems, .. } => {
            for e in elems {
                rename_col_in_expr(e, old, new);
            }
        }
        Expr::Subscript { array, indices } => {
            rename_col_in_expr(array, old, new);
            for i in indices {
                rename_col_in_expr(i, old, new);
            }
        }
        Expr::Slice { array, bounds } => {
            rename_col_in_expr(array, old, new);
            for (l, u) in bounds {
                if let Some(l) = l {
                    rename_col_in_expr(l, old, new);
                }
                if let Some(u) = u {
                    rename_col_in_expr(u, old, new);
                }
            }
        }
        Expr::Not(a) => rename_col_in_expr(a, old, new),
        Expr::BitNot(a) => rename_col_in_expr(a, old, new),
        Expr::Neg(a) => rename_col_in_expr(a, old, new),
        // v0.55: rename inside every CASE arm.
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                rename_col_in_expr(o, old, new);
            }
            for (k, r) in whens {
                rename_col_in_expr(k, old, new);
                rename_col_in_expr(r, old, new);
            }
            if let Some(e) = else_ {
                rename_col_in_expr(e, old, new);
            }
        }
        Expr::Like { expr, pattern, .. } => {
            rename_col_in_expr(expr, old, new);
            rename_col_in_expr(pattern, old, new);
        }
        // v0.68: regex match, like LIKE.
        Expr::Regex { expr, pattern, .. } => {
            rename_col_in_expr(expr, old, new);
            rename_col_in_expr(pattern, old, new);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            rename_col_in_expr(expr, old, new);
            rename_col_in_expr(low, old, new);
            rename_col_in_expr(high, old, new);
        }
        Expr::IsBool { expr, .. } | Expr::IsNull { expr, .. } => rename_col_in_expr(expr, old, new),
        Expr::IsDistinctFrom { left, right, .. } => {
            rename_col_in_expr(left, old, new);
            rename_col_in_expr(right, old, new);
        }
        Expr::Extract { from, .. } => rename_col_in_expr(from, old, new),
        Expr::Cmp { left, right, .. } => {
            rename_col_in_expr(left, old, new);
            rename_col_in_expr(right, old, new);
        }
        Expr::Func { args, .. } => {
            for a in args {
                rename_col_in_expr(a, old, new);
            }
        }
        Expr::Literal(_) | Expr::Param(_) | Expr::ResolvedCol { .. } | Expr::Agg { .. } => {}
        // v1.30: ordered-set aggregates resolve like plain aggregates.
        Expr::WithinGroup { .. } => {}
        Expr::ScalarSub(_)
        | Expr::JsonArraySubq { .. }
        | Expr::ArraySubquery(_)
        | Expr::InSub { .. }
        | Expr::Quantified { .. }
        | Expr::UserOp { .. }
        | Expr::Exists { .. } => {}
        // v0.10: windows cannot appear in constraints; nothing to rename.
        Expr::Window { .. } => {}
    }
}

/// v0.72: run a comma-separated ALTER TABLE action list left to right
/// in one statement (PG19). The per-action checks (ownership, temp
/// rejection) apply to each action; the statement stays atomic through
/// the shared write log.
pub(crate) fn exec_alter(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
) -> Result<ExecResult, ExecError> {
    exec_alter_flags(eng, ctx, name, actions, false)
}

/// v1.97: ALTER TABLE statement entry (dispatch): honors
/// IF EXISTS (missing relation -> quiet success) and routes
/// RENAME COLUMN addressed at a view/matview to the view rename
/// path (PG19 accepts ALTER TABLE on views).
pub(crate) fn exec_alter_stmt(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
    if_exists: bool,
    only: bool,
) -> Result<ExecResult, ExecError> {
    // v2.67: pg_locks bookkeeping — record PG19's lock levels for
    // each action, but only when the whole statement succeeded.
    let r = exec_alter_stmt_inner(eng, ctx, name, actions, if_exists, only);
    if r.is_ok() {
        for action in actions {
            record_alter_locks(eng, ctx, name, action);
        }
    }
    r
}

fn exec_alter_stmt_inner(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
    if_exists: bool,
    only: bool,
) -> Result<ExecResult, ExecError> {
    let is_table = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .is_some();
    if !is_table {
        let is_view = eng.db.find_view(name, ctx.snap, ctx.own).is_some();
        // v2.18: ALTER VIEW ALTER COLUMN SET/DROP DEFAULT.
        if is_view
            && !actions.is_empty()
            && actions.iter().all(|a| {
                matches!(
                    a,
                    AlterAction::AlterColumnSetDefault { .. }
                        | AlterAction::AlterColumnDropDefault { .. }
                )
            })
        {
            return exec_alter_view_column_default(eng, ctx, name, actions);
        }
        // v2.18: ALTER VIEW SET/RESET (reloptions) (PG19 view.c).
        if is_view
            && !actions.is_empty()
            && actions.iter().all(|a| {
                matches!(
                    a,
                    AlterAction::SetRelOptions { .. } | AlterAction::ResetRelOptions { .. }
                )
            })
        {
            return exec_alter_view_reloptions(eng, ctx, name, actions);
        }
        // v2.37: ALTER VIEW ... OWNER TO (PG19 AlterTableStmt on a
        // view changes pg_class.relowner).
        if is_view && actions.len() == 1 && matches!(actions[0], AlterAction::OwnerTo { .. }) {
            if let AlterAction::OwnerTo { new_owner } = &actions[0] {
                return exec_alter_view_owner_to(eng, ctx, name, new_owner);
            }
        }
        if is_view
            && !actions.is_empty()
            && actions
                .iter()
                .all(|a| matches!(a, AlterAction::RenameColumn { .. }))
        {
            for action in actions {
                if let AlterAction::RenameColumn { old, new } = action {
                    exec_alter_view_rename_column_tag(eng, ctx, name, old, new, "ALTER TABLE")?;
                }
            }
            return Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            });
        }
        if if_exists {
            return Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            });
        }
    }
    exec_alter_flags(eng, ctx, name, actions, only)
}

pub(crate) fn exec_alter_flags(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
    only: bool,
) -> Result<ExecResult, ExecError> {
    // v2.69 (cluster B1): with two or more ALTER COLUMN TYPE actions
    // in one statement, precompute every conversion against the
    // original table image before any action mutates the schema.
    let type_actions = actions
        .iter()
        .filter(|a| matches!(a, AlterAction::AlterColumnType { .. }))
        .count();
    let precomputed_here =
        type_actions >= 2 && ALTER_TYPE_PRECOMPUTED.with(|c| c.borrow().is_empty());
    if precomputed_here {
        let map = precompute_alter_type_values(eng, ctx, name, actions)?;
        ALTER_TYPE_PRECOMPUTED.with(|c| *c.borrow_mut() = map);
    }
    let res = exec_alter_flags_inner(eng, ctx, name, actions, only);
    if precomputed_here {
        ALTER_TYPE_PRECOMPUTED.with(|c| c.borrow_mut().clear());
    }
    res
}

/// v2.69 (cluster B1): evaluate every ALTER COLUMN TYPE conversion
/// of a multi-action ALTER TABLE against the table as it exists
/// BEFORE the statement runs, mirroring PG19's single rewrite over
/// the original tupdesc. Mirrors the conversion semantics of
/// alter_column_type_ext's live-row branch (USING expression, then
/// domain / named-type / plain assignment cast handling).
fn precompute_alter_type_values(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
) -> Result<std::collections::HashMap<(String, String), Vec<Value>>, ExecError> {
    let mut out: std::collections::HashMap<(String, String), Vec<Value>> =
        std::collections::HashMap::new();
    let Some(t) = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(out);
    };
    let schema: Vec<QCol> = t
        .columns
        .iter()
        .map(|(n, ty)| QCol {
            qual: name.to_string(),
            name: n.clone(),
            ty: ty.clone(),
            hidden: false,
            src_ord: 0,
        })
        .collect();
    for action in actions {
        let AlterAction::AlterColumnType {
            name: col,
            col_type,
            named_type,
            using_expr,
            collate: _,
        } = action
        else {
            continue;
        };
        let Some(idx) = t.columns.iter().position(|(n, _)| n == col) else {
            continue;
        };
        let named_is_domain = match named_type {
            Some(n) => matches!(eng.db.find_type(n), Some(st) if st.domain.is_some()),
            None => false,
        };
        let mut vals: Vec<Value> = Vec::with_capacity(t.rows.len());
        for rv in &t.rows {
            let old = rv.values.get(idx).cloned().unwrap_or(Value::Null);
            let converted = if let Some(u) = using_expr {
                let mut lock_ids = Vec::new();
                let mut q = Q {
                    eng: &mut *eng,
                    snap: ctx.snap,
                    own: ctx.own,
                    all_xids: ctx.all_xids.clone(),
                    session: ctx.session,
                    role: ctx.role,
                    read_only: false,
                    depth: 0,
                    lock_ids: &mut lock_ids,
                    ctes: Vec::new(),
                    wctx: None,
                    srf_vals: Vec::new(),
                    grouping_union: None,
                    grouping_frame: Vec::new(),
                    priv_scopes: Vec::new(),
                    priv_role_override: None,
                    hashed_exists: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    immutable_fn_cache: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    plan_fold_memo: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    hashed_in: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                    pending_updates: None,
                    write: None,
                };
                let frame = Scope {
                    schema: &schema,
                    row: &rv.values,
                    prov: None,
                };
                let v = eval_expr(&mut q, &[frame], u)?;
                if matches!(v, Value::Null) {
                    v
                } else if named_is_domain {
                    eval_cast_named(&mut q, &v, named_type.as_ref().unwrap())?
                } else if named_type.is_some() {
                    v
                } else {
                    eval_cast(&v, *col_type)?
                }
            } else if matches!(old, Value::Null) || named_type.is_some() {
                old
            } else {
                eval_cast(&old, *col_type)?
            };
            vals.push(converted);
        }
        out.insert((name.to_string(), col.clone()), vals);
    }
    Ok(out)
}

fn exec_alter_flags_inner(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
    only: bool,
) -> Result<ExecResult, ExecError> {
    for action in actions {
        // v2.36: foreign-table restrictions + metadata maintenance.
        let mkey = foreign_meta_key(&eng.db, name);
        if let Some(mk) = &mkey {
            let base = name.rsplit('.').next().unwrap_or(name);
            match action {
                AlterAction::AddColumn { pkey: Some(_), .. } => {
                    return Err(exec_err(
                        "0A000",
                        "primary key constraints are not supported on foreign tables",
                    ));
                }
                AlterAction::AddColumn { uniques, .. } if !uniques.is_empty() => {
                    return Err(exec_err(
                        "0A000",
                        "unique constraints are not supported on foreign tables",
                    ));
                }
                AlterAction::AddColumn { fks, .. } if !fks.is_empty() => {
                    return Err(exec_err(
                        "0A000",
                        "foreign key constraints are not supported on foreign tables",
                    ));
                }
                AlterAction::AlterColumnType {
                    using_expr: Some(_),
                    ..
                } => {
                    return Err(exec_err("42809", format!("\"{}\" is not a table", base)));
                }
                AlterAction::AlterConstraint { name: cname, .. } => {
                    let mut e = exec_err(
                        "42809",
                        format!(
                            "cannot alter constraint \"{}\" on relation \"{}\"",
                            cname, base
                        ),
                    );
                    e.detail =
                        Some("This operation is not supported for foreign tables.".to_string());
                    return Err(e);
                }
                // v2.36: PK / UNIQUE / FK constraints cannot be
                // added to a foreign table (0A000, parse-analysis
                // texts from parse_utilcmd.c).
                AlterAction::AddConstraint { pkey: Some(_), .. } => {
                    return Err(exec_err(
                        "0A000",
                        "primary key constraints are not supported on foreign tables",
                    ));
                }
                AlterAction::AddConstraint {
                    unique: Some(_), ..
                } => {
                    return Err(exec_err(
                        "0A000",
                        "unique constraints are not supported on foreign tables",
                    ));
                }
                AlterAction::AddConstraint { fk: Some(_), .. } => {
                    return Err(exec_err(
                        "0A000",
                        "foreign key constraints are not supported on foreign tables",
                    ));
                }
                _ => {}
            }
            let _ = mk;
        }
        // Pre-capture the dropped column's index for meta realign.
        let drop_idx = match action {
            AlterAction::DropColumn { name: col, .. } => eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .and_then(|t| t.columns.iter().position(|(n, _)| n == col)),
            _ => None,
        };
        exec_alter_one(eng, ctx, name, action, only)?;
        if let Some(mk) = &mkey {
            match action {
                AlterAction::AddColumn { fdw_options, .. } => {
                    let opts = create_options(fdw_options)?;
                    let meta = eng.db.foreign_tables.get_mut(mk).unwrap();
                    meta.col_options.push(opts);
                    if meta.col_comments.len() < meta.col_options.len() {
                        meta.col_comments.push(None);
                    }
                }
                AlterAction::DropColumn { .. } => {
                    if let Some(i) = drop_idx {
                        let meta = eng.db.foreign_tables.get_mut(mk).unwrap();
                        if i < meta.col_options.len() {
                            meta.col_options.remove(i);
                        }
                        if i < meta.col_comments.len() {
                            meta.col_comments.remove(i);
                        }
                    }
                }
                AlterAction::RenameTo { new_name } => {
                    if let Some(meta) = eng.db.foreign_tables.remove(mk) {
                        let new_key = if mk.contains('.') {
                            let schema = mk.rsplit_once('.').map(|(s, _)| s).unwrap_or("");
                            format!("{}.{}", schema, new_name)
                        } else {
                            new_name.clone()
                        };
                        eng.db.foreign_tables.insert(new_key, meta);
                    }
                }
                AlterAction::SetSchema { schema } => {
                    if let Some(meta) = eng.db.foreign_tables.remove(mk) {
                        let base = mk.rsplit('.').next().unwrap_or(mk).to_string();
                        eng.db
                            .foreign_tables
                            .insert(format!("{}.{}", schema, base), meta);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

pub(crate) fn exec_alter_one(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    action: &AlterAction,
    only: bool,
) -> Result<ExecResult, ExecError> {
    // v0.11: every ALTER TABLE needs owner-or-superuser.
    // v1.96: OWNER TO has its own PG19 rule (inheritance-aware
    // current-owner check + SET ROLE ability for the new owner),
    // enforced inside alter_owner_to.
    if !matches!(action, AlterAction::OwnerTo { .. }) {
        require_table_owner(eng, ctx, name)?;
    }
    // v0.77: ALTER TABLE on temp tables is supported — `alter_swap`
    // branches to a temp-safe path (`alter_swap_temp`) since the
    // versioned-catalog machinery only knows permanent tables.
    // v2.54: ATTACH PARTITION's commit path (commit_table_version)
    // has been temp-safe since v1.80, so temp+temp attaches run;
    // PG19 bars only the MIXED cases, with 42809 either way
    // (tablecmds.c ATExecAttachPartition).
    if let AlterAction::AttachPartition { child, .. } = action {
        let parent_temp = eng.db.is_temp_table(ctx.session, name);
        let child_temp = eng.db.is_temp_table(ctx.session, child);
        if parent_temp != child_temp {
            return Err(exec_err(
                "42809",
                format!(
                    "cannot attach a {} relation as partition of {} relation \"{}\"",
                    if child_temp { "temporary" } else { "permanent" },
                    if parent_temp {
                        "temporary"
                    } else {
                        "permanent"
                    },
                    name.rsplit('.').next().unwrap_or(name)
                ),
            ));
        }
    }
    match action {
        AlterAction::AddColumn {
            name: col,
            if_not_exists,
            col_type,
            collate,
            named_type,
            bit_typmod,
            not_null,
            default,
            serial,
            compression,
            identity,
            checks,
            uniques,
            pkey,
            fks,
            fdw_options,
            generated,
        } => {
            // v2.36: PG19 ATExecAddColumn — a column cannot be
            // added directly to a partition (42809); parent-driven
            // propagation (recursing) is exempt.
            if !ADD_COLUMN_PROPAGATING.with(|c| c.get()) {
                let is_partition = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.parent.is_some()));
                if is_partition {
                    return Err(exec_err(
                        "42809",
                        "cannot add column to a partition".to_string(),
                    ));
                }
            }
            // v2.16: ADD COLUMN IF NOT EXISTS — an existing column
            // is a NOTICE-level skip of the whole action (PG19
            // ATExecAddColumn, the if_not_exists path).
            if *if_not_exists {
                let exists = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|t| t.columns.iter().any(|(cn, _)| cn == col));
                if exists {
                    return Ok(ExecResult::Command {
                        tag: "ALTER TABLE".to_string(),
                    });
                }
            }
            // v1.97: PG19 ATExecAddColumn — ONLY with inheritance /
            // partition children would put them out of step.
            if only && !rename_descendants(eng, ctx, name).is_empty() {
                return Err(exec_err(
                    "42P16",
                    "column must be added to child tables too".to_string(),
                ));
            }
            // v1.96: PG19 type-USAGE check for the new column's type
            // (and cast targets in its CHECK/DEFAULT clauses).
            if let Some(n) = named_type {
                check_type_usage(eng, ctx, n)?;
            }
            // v2.69 (cluster B2): PG19 CheckAttributeType (heap.c) —
            // a column whose type is, or recursively contains, the
            // table's own rowtype is 42P16 "composite type <t> cannot
            // be made a member of itself". Containment walks arrays,
            // domains, CREATE TYPE composites and table rowtypes.
            if let Some(n) = named_type {
                if type_contains_rowtype(eng, n, name) {
                    return Err(exec_err(
                        "42P16",
                        format!(
                            "composite type {} cannot be made a member of itself",
                            name.rsplit('.').next().unwrap_or(name)
                        ),
                    ));
                }
            }
            for c in checks {
                check_expr_cast_usages(eng, ctx, &c.expr)?;
            }
            if let Some(crate::sql::DefaultExpr::Expr(e)) = default {
                check_expr_cast_usages(eng, ctx, e)?;
            }
            // v2.28: PG19 ATExecAddColumn — an identity column
            // cannot be added recursively: a non-partitioned table
            // with inheritance children rejects it (42P16).
            if identity.is_some() {
                let t = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session);
                let partitioned = t
                    .as_ref()
                    .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.is_partitioned));
                if !partitioned && !direct_inheritance_children(eng, ctx, name).is_empty() {
                    return Err(exec_err(
                        "42P16",
                        "cannot recursively add identity column to table that has child tables"
                            .to_string(),
                    ));
                }
            }
            // v2.56: PG19 virtual generated-column restrictions for
            // ADD COLUMN: the new column's own named type (domain /
            // user-defined), and any inline UNIQUE / PRIMARY KEY /
            // FOREIGN KEY declared over it.
            if let Some((_, stored)) = generated {
                if !*stored {
                    if let Some(n) = named_type {
                        let leaf_n = n.rsplit('.').next().unwrap_or(n);
                        if eng
                            .db
                            .find_type(leaf_n)
                            .is_some_and(|st| st.domain.is_some())
                        {
                            check_virtual_gen_col_type(eng, col, Some(leaf_n), None)?;
                        } else if eng.db.find_type(leaf_n).is_some()
                            || matches!(col_type, ColType::Composite)
                        {
                            check_virtual_gen_col_type(eng, col, None, Some(leaf_n))?;
                        }
                    }
                }
                if let Some(t0) = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                {
                    let mut cols = t0.columns.clone();
                    cols.push((col.to_string(), col_type.clone()));
                    let mut gc = t0.gen_cols.clone();
                    while gc.len() < cols.len() {
                        gc.push(None);
                    }
                    gc[cols.len() - 1] = generated.clone();
                    for u in uniques {
                        check_unique_gen_columns(&cols, &gc, u, false)?;
                    }
                    if let Some(pk) = pkey {
                        check_unique_gen_columns(&cols, &gc, pk, true)?;
                    }
                    for fk in fks {
                        check_fk_gen_columns(&cols, &gc, fk)?;
                    }
                }
            }
            let res = alter_add_column(
                eng,
                ctx,
                name,
                col,
                col_type,
                *bit_typmod,
                *not_null,
                default,
                *serial,
                compression,
                checks,
                uniques,
                pkey,
                fks,
                collate.as_deref(),
                identity.clone(),
                generated.clone(),
            );
            // v0.69: propagate ADD COLUMN to partitions (PG does this).
            // v2.27: PG19 ATExecAddColumn recurses to ALL children,
            // inheritance children included: a child already carrying
            // the column (same type) merges (its attislocal is
            // untouched — the depth1 case), a child lacking it gains
            // it as an inherited column.
            if res.is_ok() {
                let mut children: Vec<String> = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                for c in direct_inheritance_children(eng, ctx, name) {
                    if !children.contains(&c) {
                        children.push(c);
                    }
                }
                let prev = ADD_COLUMN_PROPAGATING.with(|c| c.replace(true));
                let mut prop: Result<(), ExecError> = Ok(());
                for child in &children {
                    // v0.77: a temp table may shadow a partition child's
                    // name in this session — never propagate into it
                    // (PG resolves children by OID; we resolve by name,
                    // so skip rather than alter the wrong table). Session
                    // temp INHERITS children are not in the partition
                    // list and are propagated to normally.
                    let is_partition_child_name = eng
                        .db
                        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                        .and_then(|t| t.partition.as_ref())
                        .is_some_and(|p| p.children.iter().any(|c| c == child));
                    if is_partition_child_name && eng.db.is_temp_table(ctx.session, child) {
                        continue;
                    }
                    // Merge case: the child already has the column.
                    if let Some(ct) = eng
                        .db
                        .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                    {
                        if let Some(ci) = ct.column_index(col) {
                            if ct.columns[ci].1 == *col_type {
                                continue;
                            }
                            prop = Err(exec_err(
                                "42804",
                                format!(
                                    "child table \"{}\" has different type for column \"{}\"",
                                    child, col
                                ),
                            ));
                            break;
                        }
                    }
                    // Recurse via exec_alter to handle nested partitions.
                    // Construct the action anew (we have the parts).
                    // v2.27: plain-inheritance children receive the
                    // column and its CHECK/NOT NULL only — UNIQUE /
                    // PK / FK column constraints never inherit.
                    // v2.28: a partition child of an identity ADD
                    // COLUMN shares the parent's sequence: its
                    // default is the parent's nextval (the flag is
                    // patched onto the child after the add below).
                    let child_default = if identity.is_some() && is_partition_child_name {
                        eng.db
                            .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                            .and_then(|pt| {
                                pt.column_index(col)
                                    .and_then(|ci| pt.defaults.get(ci).cloned().flatten())
                            })
                            .or_else(|| default.clone())
                    } else {
                        default.clone()
                    };
                    let child_action = AlterAction::AddColumn {
                        name: col.clone(),
                        if_not_exists: *if_not_exists,
                        col_type: *col_type,
                        collate: collate.clone(),
                        named_type: named_type.clone(),
                        bit_typmod: *bit_typmod,
                        not_null: *not_null,
                        default: child_default,
                        serial: *serial,
                        compression: compression.clone(),
                        identity: None,
                        checks: checks.clone(),
                        uniques: if is_partition_child_name {
                            uniques.clone()
                        } else {
                            Vec::new()
                        },
                        pkey: if is_partition_child_name {
                            pkey.clone()
                        } else {
                            None
                        },
                        fks: if is_partition_child_name {
                            fks.clone()
                        } else {
                            Vec::new()
                        },
                        fdw_options: fdw_options.clone(),
                        generated: generated.clone(),
                    };
                    if let Err(e) = exec_alter(eng, ctx, child, std::slice::from_ref(&child_action))
                    {
                        prop = Err(e);
                        break;
                    }
                    // v2.28: stamp the identity flag on the partition
                    // child (its default already points at the shared
                    // parent sequence via child_default above).
                    if let Some((always, _)) = identity {
                        if is_partition_child_name {
                            if let Some(ct) = eng
                                .db
                                .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                                .cloned()
                            {
                                if let Some(ci) = ct.column_index(col) {
                                    let mut next = ct;
                                    while next.identity.len() < next.columns.len() {
                                        next.identity.push(0);
                                    }
                                    next.identity[ci] = if *always { b'a' } else { b'd' };
                                    if let Err(e) = alter_swap(eng, ctx, child, None, next, None) {
                                        prop = Err(e);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                ADD_COLUMN_PROPAGATING.with(|c| c.set(prev));
                if let Err(e) = prop {
                    return Err(e);
                }
            }
            res
        }
        AlterAction::AlterColumnType {
            name: col,
            col_type,
            named_type,
            using_expr,
            collate,
        } => {
            // v2.69 (cluster B5): a COLLATE clause on the type
            // change rides a thread-local into alter_column_type_ext
            // (its signature is shared by the propagation paths).
            let prev_collate = ALTER_TYPE_COLLATE.with(|c| {
                c.replace(
                    collate
                        .clone()
                        .map(|cn| (name.to_string(), col.clone(), cn)),
                )
            });
            let res = alter_column_type(
                eng,
                ctx,
                name,
                col,
                col_type,
                named_type.as_deref(),
                using_expr.as_ref(),
            );
            // v1.96 finishing pass: propagate to partitions like
            // ADD COLUMN — a partition whose key uses the column
            // must fail the whole statement (PG19 ATExec on each
            // child; the partition-key guard lives in
            // alter_column_type).
            if res.is_ok() {
                let children: Vec<String> = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                for child in &children {
                    if eng.db.is_temp_table(ctx.session, child) {
                        continue;
                    }
                    // v1.97: parent-driven propagation bypasses the
                    // inherited-column guard via the tree entry
                    // (which recurses the partition tree itself).
                    alter_column_type_tree(
                        eng,
                        ctx,
                        child,
                        col,
                        col_type,
                        named_type.as_deref(),
                        using_expr.as_ref(),
                    )?;
                }
                // v2.43: plain-inheritance descendants get the type
                // change (and the USING row rewrite) too — PG19
                // ATExecAlterColumnType recurses find_all_inheritors,
                // not just the partition tree. Previously the
                // descendants' catalog type silently stayed behind
                // and their rows were never rewritten (inherit.sql
                // `select * from d` after ALTER a ... TYPE integer).
                let mut visited: Vec<String> = children.clone();
                let descs = inheritance_descendants(&eng.db, name);
                for d in &descs {
                    if d == name || visited.contains(d) {
                        continue;
                    }
                    // Tombstoned (dropped) tables still appear in
                    // the raw inheritance scan; skip the invisible.
                    if eng
                        .db
                        .find_table(d, ctx.snap, &ctx.all_xids, ctx.session)
                        .is_none()
                    {
                        continue;
                    }
                    visited.push(d.clone());
                    alter_column_type_ext(
                        eng,
                        ctx,
                        d,
                        col,
                        col_type,
                        named_type.as_deref(),
                        using_expr.as_ref(),
                        false,
                        true,
                    )?;
                    for pc in partition_descendants(eng, ctx, d) {
                        if visited.contains(&pc) {
                            continue;
                        }
                        if eng
                            .db
                            .find_table(&pc, ctx.snap, &ctx.all_xids, ctx.session)
                            .is_none()
                        {
                            continue;
                        }
                        visited.push(pc.clone());
                        alter_column_type_ext(
                            eng,
                            ctx,
                            &pc,
                            col,
                            col_type,
                            named_type.as_deref(),
                            using_expr.as_ref(),
                            false,
                            true,
                        )?;
                    }
                }
            }
            ALTER_TYPE_COLLATE.with(|c| *c.borrow_mut() = prev_collate);
            res
        }
        AlterAction::OfType { type_name } => alter_of_type(eng, ctx, name, type_name),
        AlterAction::NotOfType => alter_not_of_type(eng, ctx, name),
        AlterAction::DropColumn {
            name: col,
            cascade,
            if_exists,
        } => {
            // v2.16: DROP COLUMN IF EXISTS — a missing column is a
            // NOTICE-level skip (PG19).
            if *if_exists {
                let exists = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|t| t.columns.iter().any(|(cn, _)| cn == col));
                if !exists {
                    return Ok(ExecResult::Command {
                        tag: "ALTER TABLE".to_string(),
                    });
                }
            }
            let res = alter_drop_column(eng, ctx, name, col, *cascade);
            // v0.69: propagate DROP COLUMN to partitions.
            if res.is_ok() {
                let children: Vec<String> = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                for child in &children {
                    // v0.77: skip temp-shadowed partition children (see
                    // ADD COLUMN propagation above).
                    if eng.db.is_temp_table(ctx.session, child) {
                        continue;
                    }
                    // v1.97: propagation uses the bypass entry —
                    // the drop was authorized at the parent, so the
                    // child's inherited-column guard (PG's recursing
                    // case) must not fire.
                    drop_column_partition_tree(eng, ctx, child, col, *cascade)?;
                }
                // v2.54: propagate to plain-inheritance children
                // too (PG19 ATExecDropColumn recursion). With ONLY,
                // children keep the column but it becomes locally
                // defined there (attislocal = true; the inhcount
                // drop is by derivation).
                if only {
                    for child in direct_inheritance_children(eng, ctx, name) {
                        let Some(ct) = eng
                            .db
                            .find_table(&child, ctx.snap, &ctx.all_xids, ctx.session)
                            .cloned()
                        else {
                            continue;
                        };
                        if let Some(ci) = ct.column_index(col) {
                            if !ct.att_is_local(ci) {
                                let mut next = ct.clone();
                                next.set_att_local(ci, true);
                                alter_swap(eng, ctx, &child, None, next, None)?;
                            }
                        }
                    }
                } else {
                    drop_column_inheritance_tree(eng, ctx, name, col, *cascade)?;
                }
            }
            res
        }
        AlterAction::AddConstraint {
            check,
            unique,
            pkey,
            fk,
            notnull,
            excl,
        } => {
            // v2.44: EXCLUDE constraints take their own path (never
            // inherited, never propagated to children).
            if let Some(x) = excl {
                return alter_add_exclusion(eng, ctx, name, x);
            }
            // v2.36: PG19 — ADD PRIMARY KEY / UNIQUE on a partitioned
            // table whose subtree contains foreign tables fails at
            // the innermost such partitioned table (the backing
            // unique index cannot be built on the foreign leaves).
            if pkey.is_some() || unique.is_some() {
                let partitioned = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .is_some_and(|p| p.is_partitioned);
                if partitioned {
                    if let Some(deep) = deepest_partitioned_with_foreign(
                        &eng.db,
                        ctx.snap,
                        ctx.own,
                        ctx.session,
                        name,
                    ) {
                        let base = deep.rsplit('.').next().unwrap_or(&deep).to_string();
                        return Err(unique_index_foreign_err(&base));
                    }
                }
            }
            // v1.97: PG19 ATExecAddConstraint (FK) — ONLY cannot
            // create a foreign key on a partitioned table, since
            // the constraint must exist on every partition.
            if only {
                if let Some(f) = fk {
                    let is_partitioned = eng
                        .db
                        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                        .and_then(|t| t.partition.as_ref())
                        .is_some_and(|p| p.is_partitioned);
                    if is_partitioned {
                        return Err(exec_err(
                            "42809",
                            format!(
                                "cannot use ONLY for foreign key on partitioned table \"{}\" referencing relation \"{}\"",
                                name, f.ref_table
                            ),
                        ));
                    }
                }
                // v1.97: PG19 — a CHECK or NOT NULL constraint cannot
                // be added to ONLY a partitioned parent that has
                // partitions (42P16 "constraint must be added to
                // child tables too"). For plain inheritance parents
                // PG treats ONLY as NO INHERIT (allowed).
                if check.is_some() || notnull.is_some() {
                    let t = eng
                        .db
                        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session);
                    let partitioned_with_children = t.is_some_and(|t| {
                        t.partition
                            .as_ref()
                            .is_some_and(|p| p.is_partitioned && !p.children.is_empty())
                    });
                    if partitioned_with_children {
                        return Err(exec_err(
                            "42P16",
                            "constraint must be added to child tables too".to_string(),
                        ));
                    }
                }
            }
            let res = alter_add_constraint(eng, ctx, name, check, unique, pkey, fk, notnull);
            // v2.55: referenced-side clones for a freshly added FK
            // over a partitioned referenced table.
            if res.is_ok() && fk.is_some() {
                crate::exec::constraint::init_ref_clones_for_table(eng, ctx, name);
            }
            // v0.70: propagate ADD CONSTRAINT to partitions (PG does
            // this). Per-child backing indexes get per-table names via
            // `constraint_index_name`, so siblings never collide.
            // v2.27: CHECK and NOT NULL adds also propagate to plain
            // INHERITS children (PG19 ATExecAddConstraint recursion —
            // only those two kinds inherit); UNIQUE/PK/FK stay
            // partition-only. Children receive the copy non-local;
            // a child already carrying the identical definition
            // merges inside alter_add_constraint, and a same-name
            // different definition aborts the whole statement 42710.
            if res.is_ok() {
                let con_name: Option<&str> = check
                    .as_ref()
                    .map(|c| c.name.as_str())
                    .or(unique.as_ref().map(|u| u.name.as_str()))
                    .or(pkey.as_ref().map(|p| p.name.as_str()))
                    .or(fk.as_ref().map(|f| f.name.as_str()))
                    .or(notnull.as_ref().map(|n| n.name.as_str()));
                let check_like = check.is_some() || notnull.is_some();
                // v2.27: a NO INHERIT check / not-null never
                // propagates to inheritance children (that is its
                // whole point; PG19 connoinherit).
                let no_inherit_add = check.as_ref().is_some_and(|c| c.no_inherit)
                    || notnull.as_ref().is_some_and(|n| n.no_inherit);
                let mut children: Vec<String> = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                // v2.70 (D1): PG19 — ALTER TABLE ONLY <partitioned>
                // ADD PRIMARY KEY / UNIQUE does NOT propagate to the
                // partitions: the parent index stays INVALID until a
                // matching child index is attached with ALTER INDEX
                // ... ATTACH PARTITION, and each child may ADD its
                // own constraint meanwhile (replica_identity's
                // test_replica_identity4). CHECK/NOT NULL ONLY adds
                // on a partitioned parent already errored above;
                // FK ONLY already errored above.
                if only && !check_like {
                    children.clear();
                }
                if check_like && !no_inherit_add {
                    for c in direct_inheritance_children(eng, ctx, name) {
                        if !children.contains(&c) {
                            children.push(c);
                        }
                    }
                }
                // v2.43: children inherit the constraint under the
                // name it landed with on the parent (PG clones the
                // parent's pg_constraint row). An unnamed ADD was
                // auto-named from the PARENT's table inside
                // alter_add_constraint; without this read-back each
                // child would auto-name from itself (bc_aa_check
                // instead of ac_aa_check) and locality would break.
                let mut check = (*check).clone();
                let mut notnull = (*notnull).clone();
                // v2.55: same read-back for FKs — an unnamed ADD
                // auto-named from the parent must propagate under
                // the parent's name (PG clones keep the name;
                // ref22's clone is ref_f1_f2_fkey, not
                // ref22_f1_f2_fkey).
                let mut fk = (*fk).clone();
                if let Some(f) = fk.as_mut() {
                    if f.name.is_empty() {
                        if let Some(pt) =
                            eng.db
                                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                        {
                            if let Some(stored) = pt.fks.iter().find(|x| {
                                x.cols == f.cols
                                    && x.ref_table == f.ref_table
                                    && x.ref_cols == f.ref_cols
                            }) {
                                f.name = stored.name.clone();
                            }
                        }
                    }
                }
                let fk = &fk;
                if let Some(pt) = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                {
                    if let Some(c) = check.as_mut() {
                        if c.name.is_empty() {
                            if let Some(stored) = pt.checks.iter().find(|x| {
                                x.kind == crate::sql::CheckKind::Check
                                    && format!("{:?}", x.expr) == format!("{:?}", c.expr)
                            }) {
                                c.name = stored.name.clone();
                            }
                        }
                    }
                    if let Some(n) = notnull.as_mut() {
                        if n.name.is_empty() {
                            if let Some(stored) = pt.checks.iter().find(|x| {
                                x.kind == crate::sql::CheckKind::NotNull
                                    && crate::sql::check_expr_column(&x.expr).as_deref()
                                        == Some(n.col.as_str())
                            }) {
                                n.name = stored.name.clone();
                            }
                        }
                    }
                }
                let check = &check;
                let notnull = &notnull;
                let prev = ADD_CONSTRAINT_PROPAGATING.with(|c| c.replace(true));
                let mut prop: Result<(), ExecError> = Ok(());
                for child in &children {
                    // v0.77: skip temp-shadowed partition children (see
                    // ADD COLUMN propagation above). Session temp
                    // INHERITS children are real children and are not
                    // skipped (they are not in the partition list).
                    let is_partition_child_name = eng
                        .db
                        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                        .and_then(|t| t.partition.as_ref())
                        .is_some_and(|p| p.children.iter().any(|c| c == child));
                    if is_partition_child_name && eng.db.is_temp_table(ctx.session, child) {
                        continue;
                    }
                    if !check_like {
                        // Skip children that already carry this
                        // constraint (e.g. inherited at CREATE
                        // PARTITION OF time); CHECK/NOT NULL adds fall
                        // through to the merge logic instead.
                        let already = con_name.is_some_and(|n| {
                            eng.db
                                .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                                .is_some_and(|t| table_has_constraint(t, n))
                        });
                        if already {
                            continue;
                        }
                    }
                    let child_action = AlterAction::AddConstraint {
                        check: (*check).clone(),
                        unique: unique.clone(),
                        pkey: pkey.clone(),
                        fk: fk.clone(),
                        notnull: (*notnull).clone(),
                        excl: None,
                    };
                    if let Err(e) = exec_alter(eng, ctx, child, std::slice::from_ref(&child_action))
                    {
                        prop = Err(e);
                        break;
                    }
                }
                ADD_CONSTRAINT_PROPAGATING.with(|c| c.set(prev));
                prop?;
            }
            res
        }
        AlterAction::ValidateConstraint { name: con } => {
            // v1.97: PG19 ATExecValidateConstraint — validate the
            // existing rows against a NOT VALID constraint, then
            // mark it valid.
            let t = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
                .clone();
            // v2.15: an FK (or unique) constraint can be validated too
            // (PG19 ATExecValidateConstraint handles every constraint
            // kind); the pre-v2.15 arm only searched CHECKs, so a
            // NOT VALID FK could never become valid (42704).
            if let Some(fk) = t.fks.iter().find(|f| &f.name == con).cloned() {
                // v2.48: PG19 ATExecValidateConstraint — a NOT ENFORCED
                // constraint can never be validated (55000), FK arm
                // included (the CHECK arm below has the same rule).
                if !fk.enforced {
                    return Err(exec_err(
                        "55000",
                        "cannot validate NOT ENFORCED constraint".to_string(),
                    ));
                }
                if fk.not_valid {
                    // v2.48: PG19 FK validation privilege semantics
                    // (foreign_key.sql SET ROLE section): the bulk
                    // validation query runs as the current role and
                    // needs SELECT on the referenced columns of the
                    // referenced table; when the role lacks SELECT on
                    // the FK table itself, validation falls back to a
                    // per-row check that instead requires UPDATE
                    // privilege (any column) on the referenced table.
                    // Both failures are 42501 "permission denied for
                    // table <referenced>".
                    {
                        let closure =
                            crate::storage::role_closure(&eng.db, ctx.role, ctx.snap, ctx.own);
                        // PG19 ri_triggers.c RI_Initial_Check + the
                        // per-row RI_FKey_check_ins fallback: the bulk
                        // LEFT JOIN needs SELECT (table-level, or on
                        // every key column) on both tables; failing
                        // that, the per-row FOR KEY SHARE lookup still
                        // needs SELECT on every referenced key column
                        // plus UPDATE on any one referenced-table
                        // column. Net denial rule below.
                        let fk_sel = crate::storage::table_privs_in(
                            &eng.db, ctx.role, &t, &closure, ctx.snap, ctx.own,
                        ) & crate::storage::PRIV_SELECT
                            == crate::storage::PRIV_SELECT
                            || fk.cols.iter().all(|cn| {
                                crate::storage::column_privs_in(
                                    &eng.db, ctx.role, &t, cn, &closure, ctx.snap, ctx.own,
                                ) & crate::storage::PRIV_SELECT
                                    == crate::storage::PRIV_SELECT
                            });
                        if let Some(rt) = eng
                            .db
                            .find_table(&fk.ref_table, ctx.snap, &ctx.all_xids, ctx.session)
                            .cloned()
                        {
                            let ref_cols: Vec<String> = if fk.ref_cols.is_empty() {
                                TableMeta::of(&rt)
                                    .pkey
                                    .as_ref()
                                    .map(|pk| pk.cols.clone())
                                    .unwrap_or_default()
                            } else {
                                fk.ref_cols.clone()
                            };
                            let pk_key_sel = crate::storage::table_privs_in(
                                &eng.db, ctx.role, &rt, &closure, ctx.snap, ctx.own,
                            ) & crate::storage::PRIV_SELECT
                                == crate::storage::PRIV_SELECT
                                || ref_cols.iter().all(|cn| {
                                    crate::storage::column_privs_in(
                                        &eng.db, ctx.role, &rt, cn, &closure, ctx.snap, ctx.own,
                                    ) & crate::storage::PRIV_SELECT
                                        == crate::storage::PRIV_SELECT
                                });
                            let pk_upd_any = crate::storage::table_privs_in(
                                &eng.db, ctx.role, &rt, &closure, ctx.snap, ctx.own,
                            ) & crate::storage::PRIV_UPDATE
                                == crate::storage::PRIV_UPDATE
                                || rt.columns.iter().any(|(cn, _)| {
                                    crate::storage::column_privs_in(
                                        &eng.db, ctx.role, &rt, cn, &closure, ctx.snap, ctx.own,
                                    ) & crate::storage::PRIV_UPDATE
                                        == crate::storage::PRIV_UPDATE
                                });
                            let denied = !pk_key_sel || (!fk_sel && !pk_upd_any);
                            if denied {
                                return Err(exec_err(
                                    "42501",
                                    format!(
                                        "permission denied for table \"{}\"",
                                        fk.ref_table.rsplit('.').next().unwrap_or(&fk.ref_table)
                                    ),
                                ));
                            }
                        }
                    }
                    validate_fk_rows(eng, ctx, &t, name, &fk)?;
                    let mut next = t.clone();
                    for f in next.fks.iter_mut() {
                        if &f.name == con {
                            f.not_valid = false;
                        }
                    }
                    alter_swap(eng, ctx, name, None, next, None)?;
                }
                // PG validates the partition clones too (matched by
                // name, or by FK shape for per-leaf-named clones).
                let children: Vec<String> = t
                    .partition
                    .as_ref()
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                for child in &children {
                    let child_con: Option<String> = eng
                        .db
                        .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                        .and_then(|ct| {
                            ct.fks
                                .iter()
                                .find(|f| {
                                    &f.name == con
                                        || (f.cols == fk.cols
                                            && f.ref_table == fk.ref_table
                                            && f.ref_cols == fk.ref_cols)
                                })
                                .map(|f| f.name.clone())
                        });
                    if let Some(child_con) = child_con {
                        let child_action = AlterAction::ValidateConstraint { name: child_con };
                        exec_alter(eng, ctx, child, std::slice::from_ref(&child_action))?;
                    }
                }
                return Ok(ExecResult::Command {
                    tag: "ALTER TABLE".to_string(),
                });
            }
            let Some(cd) = t.checks.iter().find(|c| &c.name == con).cloned() else {
                return Err(exec_err(
                    "42704",
                    format!(
                        "constraint \"{}\" for relation \"{}\" does not exist",
                        con, name
                    ),
                ));
            };
            // PG19 ATExecValidateConstraint: a NOT ENFORCED
            // constraint can never be validated (55000).
            if !cd.enforced {
                return Err(exec_err(
                    "55000",
                    "cannot validate NOT ENFORCED constraint".to_string(),
                ));
            }
            if cd.not_valid {
                let rows: Vec<Row> = t
                    .rows
                    .iter()
                    .filter(|rv| row_visible(rv, ctx.snap, &ctx.all_xids))
                    .map(|rv| rv.values.clone())
                    .collect();
                let qcols: Vec<QCol> = t
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, (cn, ct))| QCol {
                        qual: name.to_string(),
                        name: cn.clone(),
                        ty: ct.clone(),
                        hidden: false,
                        src_ord: i as u32,
                    })
                    .collect();
                let mut lock_ids = Vec::new();
                let mut q = Q {
                    eng: &mut *eng,
                    snap: ctx.snap,
                    own: ctx.own,
                    all_xids: ctx.all_xids.clone(),
                    session: ctx.session,
                    role: ctx.role,
                    read_only: true,
                    depth: 0,
                    lock_ids: &mut lock_ids,
                    ctes: Vec::new(),
                    wctx: None,
                    srf_vals: Vec::new(),
                    grouping_union: None,
                    grouping_frame: Vec::new(),
                    priv_scopes: Vec::new(),
                    priv_role_override: None,
                    hashed_exists: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    immutable_fn_cache: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    plan_fold_memo: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    hashed_in: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                    pending_updates: None,
                    write: None,
                };
                for values in &rows {
                    let frame = Scope {
                        schema: &qcols,
                        row: values,
                        prov: None,
                    };
                    let v = eval_expr(&mut q, &[frame], &cd.expr)?;
                    if matches!(v, Value::Bool(false)) {
                        return Err(match cd.kind {
                            crate::sql::CheckKind::NotNull => {
                                let mut refs: Vec<(Option<String>, String)> = Vec::new();
                                crate::sql::collect_col_refs(&cd.expr, &mut refs);
                                let col = refs.first().map(|(_, c)| c.clone()).unwrap_or_default();
                                exec_err(
                                    "23502",
                                    format!(
                                        "column \"{}\" of relation \"{}\" contains null values",
                                        col, name
                                    ),
                                )
                            }
                            crate::sql::CheckKind::Check => exec_err(
                                "23514",
                                format!(
                                    "check constraint \"{}\" of relation \"{}\" is violated by some row",
                                    con, name
                                ),
                            ),
                        });
                    }
                }
                let mut next = t.clone();
                for c in next.checks.iter_mut() {
                    if &c.name == con {
                        c.not_valid = false;
                    }
                }
                alter_swap(eng, ctx, name, None, next, None)?;
                // v2.16: PG19 validates the whole hierarchy — the
                // copies on inheritance descendants and partition
                // children are validated too (the error names the
                // relation holding the violating row, e.g. attmp6
                // under attmp3). A NO INHERIT check has no
                // descendant copies, so nothing is found for it.
                let mut desc: Vec<String> = inheritance_descendants(&eng.db, name);
                if let Some(p) = t.partition.as_ref() {
                    for ch in &p.children {
                        if !desc.contains(ch) {
                            desc.push(ch.clone());
                        }
                    }
                }
                for dname in desc {
                    let has = eng
                        .db
                        .find_table(&dname, ctx.snap, &ctx.all_xids, ctx.session)
                        .is_some_and(|dt| dt.checks.iter().any(|c| &c.name == con && c.not_valid));
                    if has {
                        let child_action = AlterAction::ValidateConstraint { name: con.clone() };
                        exec_alter(eng, ctx, &dname, std::slice::from_ref(&child_action))?;
                    }
                }
            }
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        AlterAction::DropConstraint {
            name: con,
            cascade,
            if_exists,
        } => {
            // v2.44: EXCLUDE constraints drop directly (definition
            // + backing index); they are never inherited, so the
            // locality machinery below does not apply.
            {
                let has_excl = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|t| t.excls.iter().any(|x| x.name == *con));
                if has_excl {
                    let t = eng
                        .db
                        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                        .expect("checked above")
                        .clone();
                    let mut next = t.clone();
                    next.excls.retain(|x| x.name != *con);
                    if eng.db.is_temp_table(ctx.session, name) {
                        alter_swap_temp(eng, ctx, name, None, next, None)?;
                    } else {
                        alter_swap(eng, ctx, name, None, next, None)?;
                    }
                    // v2.44: the backing index carries the
                    // constraint name verbatim.
                    let ix_name = con.clone();
                    if eng.db.is_temp_table(ctx.session, name) {
                        if let Some(m) = eng.db.temp_indexes.get_mut(&ctx.session) {
                            if let Some(ix) = m.remove(&ix_name) {
                                ctx.writes.push(WriteOp::DropTempIndex {
                                    session: ctx.session,
                                    name: ix_name.clone(),
                                    index: ix,
                                });
                            }
                        }
                    } else {
                        // v2.55: resolve the backing index under its
                        // owning table's storage key.
                        let key = eng.db.index_storage_key(name, &ix_name);
                        if eng.db.find_index(&key, ctx.snap, &ctx.all_xids).is_some() {
                            drop_index_internal(eng, ctx, &key)?;
                        }
                    }
                    return Ok(ExecResult::Command {
                        tag: "ALTER TABLE".to_string(),
                    });
                }
            }
            // v2.16: DROP CONSTRAINT IF EXISTS — a missing
            // constraint is a NOTICE-level skip (PG19).
            if *if_exists {
                let exists = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|t| resolve_drop_ref_named(t, name, con).is_some());
                if !exists {
                    return Ok(ExecResult::Command {
                        tag: "ALTER TABLE".to_string(),
                    });
                }
            }
            // v2.65: PG records a dependency of a view on a PK /
            // UNIQUE constraint when the view's GROUP BY relies on
            // it for functional dependency (create_view's
            // key_dependent_view: SELECT * ... GROUP BY key over
            // the PK). Dropping such a constraint without CASCADE
            // is 2BP01.
            if !*cascade {
                let con_cols: Option<Vec<String>> = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| match resolve_drop_ref(t, con) {
                        Some(super::locality::ConRef::PKey(cols))
                        | Some(super::locality::ConRef::Unique(cols)) => Some(cols),
                        _ => None,
                    });
                if let Some(cols) = con_cols {
                    let leaf = name.rsplit('.').next().unwrap_or(name);
                    let mut dep_view: Option<String> = None;
                    'outer: for (vk, vs) in eng.db.views.iter() {
                        for v in vs.iter().filter(|v| v.dropped_xmax == 0) {
                            let on_table = v
                                .deps
                                .iter()
                                .any(|d| d == name || d.rsplit('.').next() == Some(leaf));
                            if !on_table {
                                continue;
                            }
                            let Ok(crate::sql::Stmt::Select(sel)) =
                                crate::sql::parse_statement(&v.query)
                            else {
                                continue;
                            };
                            // Simple single-table query whose
                            // GROUP BY is exactly the constraint's
                            // columns.
                            if sel.from.len() != 1 || sel.group_by.is_empty() {
                                continue;
                            }
                            let from_leaf = match &sel.from[0] {
                                crate::sql::FromItem::Table { name: tn, .. } => {
                                    tn.rsplit('.').next().unwrap_or(tn.as_str())
                                }
                                _ => continue,
                            };
                            if from_leaf != leaf {
                                continue;
                            }
                            let mut gb: Vec<&str> = Vec::new();
                            let mut simple = true;
                            for set in &sel.group_by {
                                for e in set {
                                    match e {
                                        crate::sql::Expr::Column { name: cn, .. } => {
                                            gb.push(cn.as_str())
                                        }
                                        _ => {
                                            simple = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            if simple
                                && gb.len() == cols.len()
                                && cols.iter().all(|c| gb.contains(&c.as_str()))
                            {
                                dep_view =
                                    Some(vk.rsplit('.').next().unwrap_or(vk.as_str()).to_string());
                                break 'outer;
                            }
                        }
                    }
                    if let Some(_dv) = dep_view {
                        return Err(exec_err(
                            "2BP01",
                            format!(
                                "cannot drop constraint {} on table {} because other objects depend on it",
                                con, leaf
                            ),
                        ));
                    }
                }
            }
            // v2.15: PG19 refuses to drop an FK constraint while
            // deferred events for it are pending in this
            // transaction (55000, naming the leaf that holds the
            // event — the fkpart8 case).
            {
                let is_fk = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|t| t.fks.iter().any(|f| f.name == *con));
                if is_fk {
                    if let Some(holder) =
                        crate::exec::deferred::pending_fk_event_table(eng, ctx.session, con)
                    {
                        let mut tree = partition_descendants(eng, ctx, name);
                        tree.push(name.to_string());
                        if tree.iter().any(|t| t == &holder) {
                            return Err(exec_err(
                                "55000",
                                format!(
                                    "cannot ALTER TABLE \"{}\" because it has pending trigger events",
                                    holder
                                ),
                            ));
                        }
                    }
                }
            }
            // v2.27: PG19 refuses a direct drop of a constraint
            // whose derived coninhcount is > 0 (42P16,
            // dropconstraint_internal), across BOTH inheritance and
            // partition children (v2.26 guarded only the partition
            // case, by name/shape heuristics). Drops arriving via
            // parent propagation are recursing and skip the guard —
            // the parent already decided this copy dies.
            let recursing = DROP_CONSTRAINT_RECURSING.with(|c| c.get());
            let drop_ref = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .and_then(|t| resolve_drop_ref_named(t, name, con));
            if !recursing {
                if let (Some(t), Some(r)) = (
                    eng.db
                        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session),
                    &drop_ref,
                ) {
                    if super::locality::con_inhcount(
                        &eng.db,
                        ctx.snap,
                        &ctx.all_xids,
                        ctx.session,
                        t,
                        r,
                    ) > 0
                    {
                        let bare = name.rsplit('.').next().unwrap_or(name);
                        return Err(exec_err(
                            "42P16",
                            format!(
                                "cannot drop inherited constraint \"{}\" of relation \"{}\"",
                                con, bare
                            ),
                        ));
                    }
                }
            }
            // Children are collected before the drop: their derived
            // counts are read after it (the dropped parent no longer
            // carries the constraint, so each child's count already
            // reflects the decrement PG performs).
            let children = all_direct_children(eng, ctx, name);
            let res = alter_drop_constraint(eng, ctx, name, con, *cascade);
            if res.is_ok() {
                if only {
                    // v2.27: ONLY drop (PG19 dropconstraint_internal
                    // with recurse = false): the children's copies
                    // survive; a child whose inhcount thereby reaches
                    // 0 is marked local.
                    if let Some(r) = &drop_ref {
                        for child in &children {
                            let Some(ct) =
                                eng.db
                                    .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                            else {
                                continue;
                            };
                            if !super::locality::carries(ct, r) {
                                continue;
                            }
                            if super::locality::con_inhcount(
                                &eng.db,
                                ctx.snap,
                                &ctx.all_xids,
                                ctx.session,
                                ct,
                                r,
                            ) == 0
                            {
                                localize_constraint(eng, ctx, child, r)?;
                            }
                        }
                    }
                } else if let Some(r) = &drop_ref {
                    // v2.27: recursing parent drop (PG19
                    // dropconstraint_internal): each direct child's
                    // copy is DELETED iff its inhcount has reached 0
                    // and it is not locally defined; deletion recurses
                    // through the child's own arm. Otherwise the copy
                    // survives untouched (its count already reflects
                    // the decrement by derivation).
                    let prev = DROP_CONSTRAINT_RECURSING.with(|c| c.replace(true));
                    let mut prop: Result<(), ExecError> = Ok(());
                    for child in &children {
                        let Some(ct) = eng
                            .db
                            .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                            .cloned()
                        else {
                            continue;
                        };
                        if !super::locality::carries(&ct, r) {
                            continue;
                        }
                        let inh = super::locality::con_inhcount(
                            &eng.db,
                            ctx.snap,
                            &ctx.all_xids,
                            ctx.session,
                            &ct,
                            r,
                        );
                        if inh == 0 && !super::locality::stored_is_local(&ct, r) {
                            let cname = super::locality::con_stored_name(&ct, r).unwrap_or_else(
                                || match r {
                                    super::locality::ConRef::NotNull(col) => {
                                        synth_nn_name(child, col)
                                    }
                                    _ => con.clone(),
                                },
                            );
                            let child_action = AlterAction::DropConstraint {
                                name: cname,
                                cascade: *cascade,
                                if_exists: false,
                            };
                            if let Err(e) =
                                exec_alter(eng, ctx, child, std::slice::from_ref(&child_action))
                            {
                                prop = Err(e);
                                break;
                            }
                        }
                    }
                    DROP_CONSTRAINT_RECURSING.with(|c| c.set(prev));
                    prop?;
                }
            }
            res
        }
        AlterAction::AlterColumnSetDefault { name: col, default } => {
            alter_set_default(eng, ctx, name, col, Some(default.clone()))
        }
        AlterAction::AlterColumnDropDefault { name: col } => {
            alter_set_default(eng, ctx, name, col, None)
        }
        AlterAction::AlterColumnSetNotNull { name: col } => {
            alter_set_not_null(eng, ctx, name, col, true, only)
        }
        AlterAction::AlterColumnDropNotNull { name: col } => {
            alter_set_not_null(eng, ctx, name, col, false, only)
        }
        // v2.28: identity column alters (PG19 AT_AddIdentity /
        // AT_DropIdentity / AT_SetIdentity).
        AlterAction::AlterColumnAddIdentity {
            name: col,
            always,
            opts,
        } => alter_add_identity(eng, ctx, name, col, *always, opts, only),
        AlterAction::AlterColumnDropIdentity {
            name: col,
            if_exists,
        } => alter_drop_identity(eng, ctx, name, col, *if_exists, only),
        AlterAction::AlterColumnSetIdentity {
            name: col,
            generated,
            opts,
        } => alter_set_identity(eng, ctx, name, col, *generated, opts, only),
        // v2.05: SET EXPRESSION / DROP EXPRESSION (PG19).
        AlterAction::AlterColumnSetExpression { name: col, expr } => {
            alter_column_expression(eng, ctx, name, col, Some(expr.clone()), false, only)
        }
        AlterAction::AlterColumnDropExpression {
            name: col,
            if_exists,
        } => alter_column_expression(eng, ctx, name, col, None, *if_exists, only),
        AlterAction::RenameColumn { old, new } => {
            alter_rename_column_ext(eng, ctx, name, old, new, only, true)
        }
        AlterAction::RenameTo { new_name } => alter_rename_to(eng, ctx, name, new_name),
        AlterAction::RenameConstraint { old, new } => {
            let res = alter_rename_constraint(eng, ctx, name, old, new, only);
            // v2.16: propagate to partition children carrying the
            // same constraint name (PG19 renames the constraint on
            // every partition of the tree).
            if res.is_ok() && !only {
                let children: Vec<String> = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                for child in &children {
                    if eng.db.is_temp_table(ctx.session, child) {
                        continue;
                    }
                    let has = eng
                        .db
                        .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                        .is_some_and(|t| table_has_constraint(t, old));
                    if has {
                        let child_action = AlterAction::RenameConstraint {
                            old: old.clone(),
                            new: new.clone(),
                        };
                        exec_alter(eng, ctx, child, std::slice::from_ref(&child_action))?;
                    }
                }
            }
            res
        }
        // v2.36: ALTER FOREIGN TABLE ... OPTIONS — merge into the
        // foreign table's FDW metadata (table context: unvalidated).
        AlterAction::ForeignOptions { options } => {
            let base = name.rsplit('.').next().unwrap_or(name).to_string();
            let Some(mkey) = foreign_meta_key(&eng.db, name) else {
                return Err(exec_err(
                    "42809",
                    format!("\"{}\" is not a foreign table", base),
                ));
            };
            let merged = alter_options(&eng.db.foreign_tables[&mkey].options.clone(), options)?;
            let f = eng
                .db
                .foreign_servers
                .iter()
                .find(|s| s.name == eng.db.foreign_tables[&mkey].server)
                .and_then(|s| eng.db.fdws.iter().find(|f| f.name == s.fdw))
                .cloned();
            validate_options(f.as_ref(), OptCtx::ForeignTable, &merged)?;
            eng.db.foreign_tables.get_mut(&mkey).unwrap().options = merged;
            Ok(ExecResult::Command {
                tag: "ALTER FOREIGN TABLE".to_string(),
            })
        }
        // v2.36: ALTER FOREIGN TABLE ... ALTER COLUMN c OPTIONS.
        AlterAction::AlterColumnOptions { name: col, options } => {
            let base = name.rsplit('.').next().unwrap_or(name).to_string();
            let Some(mkey) = foreign_meta_key(&eng.db, name) else {
                return Err(exec_err(
                    "42809",
                    format!("\"{}\" is not a foreign table", base),
                ));
            };
            let t = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned();
            let Some(t) = t else {
                return Err(exec_err(
                    "42P01",
                    format!("relation \"{}\" does not exist", base),
                ));
            };
            let Some(ci) = t.columns.iter().position(|(n, _)| n == col) else {
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" of relation \"{}\" does not exist", col, base),
                ));
            };
            let meta = eng.db.foreign_tables.get_mut(&mkey).unwrap();
            while meta.col_options.len() <= ci {
                meta.col_options.push(Vec::new());
            }
            let merged = alter_options(&meta.col_options[ci].clone(), options)?;
            let f = eng
                .db
                .foreign_servers
                .iter()
                .find(|s| s.name == eng.db.foreign_tables[&mkey].server)
                .and_then(|s| eng.db.fdws.iter().find(|f| f.name == s.fdw))
                .cloned();
            validate_options(f.as_ref(), OptCtx::Column, &merged)?;
            eng.db.foreign_tables.get_mut(&mkey).unwrap().col_options[ci] = merged;
            Ok(ExecResult::Command {
                tag: "ALTER FOREIGN TABLE".to_string(),
            })
        }
        AlterAction::SetSchema { schema } => alter_set_schema(eng, ctx, name, schema),
        AlterAction::SetTablespace { tablespace } => {
            // v2.34: placement is not modeled; PG validates the
            // table and the tablespace name.
            if eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .is_none()
            {
                return Err(exec_err(
                    "42P01",
                    format!("relation \"{}\" does not exist", name),
                ));
            }
            if !tablespace_exists(&eng.db, tablespace) {
                return Err(exec_err(
                    "42704",
                    format!("tablespace \"{}\" does not exist", tablespace),
                ));
            }
            // v2.34: PG rewrites the relation into the new
            // tablespace; for a temp relation the rewrite writes
            // every page through the local buffer pool.
            if eng.db.is_temp_table(ctx.session, name) {
                let key = rel_key(&eng.db, ctx.snap, ctx.own, ctx.session, name);
                record_temp_rewrite(eng, ctx.session, &key);
            }
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        AlterAction::SetLogged { logged } => {
            // v2.16: PG19 ATExecSetRelPersistence +
            // ATPrepChangePersistence, with persistence tracked in
            // db.unlogged_tables: partitioned tables reject the
            // action outright (42809, ATSimplePermissions); temp
            // tables are 42P16; an already-matching state is a
            // silent no-op (checks skipped); SET UNLOGGED refuses
            // published tables (55000) and tables referenced by a
            // permanent table's FK (42P16); SET LOGGED refuses
            // tables whose own FKs reference unlogged tables
            // (42P16). Self-referencing FKs are ignored.
            let base = name.rsplit('.').next().unwrap_or(name);
            if eng.db.is_temp_table(ctx.session, name) {
                return Err(exec_err(
                    "42P16",
                    format!(
                        "cannot change logged status of table \"{}\" because it is temporary",
                        name
                    ),
                ));
            }
            let t = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
                .clone();
            if t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
                return Err(exec_err(
                    "42809",
                    format!(
                        "ALTER action {} cannot be performed on relation \"{}\"",
                        if *logged {
                            "SET LOGGED"
                        } else {
                            "SET UNLOGGED"
                        },
                        name
                    ),
                ));
            }
            let is_unlogged =
                eng.db.unlogged_tables.contains(name) || eng.db.unlogged_tables.contains(base);
            if is_unlogged == !*logged {
                // Already in the target state: PG returns early.
            } else if *logged {
                for fk in &t.fks {
                    let target = fk.ref_table.rsplit('.').next().unwrap_or(&fk.ref_table);
                    if target == base {
                        continue;
                    }
                    if eng.db.unlogged_tables.contains(target)
                        || eng.db.unlogged_tables.contains(&fk.ref_table)
                    {
                        return Err(exec_err(
                            "42P16",
                            format!(
                                "could not change table \"{}\" to logged because it references unlogged table \"{}\"",
                                name, fk.ref_table
                            ),
                        ));
                    }
                }
                eng.db.unlogged_tables.remove(name);
                eng.db.unlogged_tables.remove(base);
            } else {
                // SET UNLOGGED: publication membership first.
                let mut in_pub = false;
                let mut in_except = false;
                for p in eng.db.publications.values() {
                    if p.except_tables.iter().any(|x| x == base || x == name) {
                        in_except = true;
                    }
                    if p.all_tables || p.tables.iter().any(|x| x == base || x == name) {
                        in_pub = true;
                    }
                }
                if in_except {
                    return Err(exec_err(
                        "55000",
                        format!(
                            "cannot change table \"{}\" to unlogged because it is referenced by a publication",
                            name
                        ),
                    ));
                }
                if in_pub {
                    return Err(exec_err(
                        "55000",
                        format!(
                            "cannot change table \"{}\" to unlogged because it is part of a publication",
                            name
                        ),
                    ));
                }
                // Incoming FKs from permanent tables block the flip.
                let all_names: Vec<String> = eng.db.tables.keys().cloned().collect();
                for other_name in &all_names {
                    if other_name == name {
                        continue;
                    }
                    let Some(other) =
                        eng.db
                            .find_table(other_name, ctx.snap, &ctx.all_xids, ctx.session)
                    else {
                        continue;
                    };
                    if eng.db.unlogged_tables.contains(other_name) {
                        continue;
                    }
                    for fk in &other.fks {
                        let target = fk.ref_table.rsplit('.').next().unwrap_or(&fk.ref_table);
                        if target == base {
                            return Err(exec_err(
                                "42P16",
                                format!(
                                    "could not change table \"{}\" to unlogged because it references logged table \"{}\"",
                                    name, other_name
                                ),
                            ));
                        }
                    }
                }
                eng.db.unlogged_tables.insert(name.to_string());
            }
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        AlterAction::ClusterOn { index } => {
            // v2.16: PG19 ATSimplePermissions — CLUSTER ON / SET
            // WITHOUT CLUSTER do not apply to partitioned tables
            // (42809).
            {
                let t = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .ok_or_else(|| {
                        exec_err("42P01", format!("relation \"{}\" does not exist", name))
                    })?;
                if t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
                    let action_name = if index.is_some() {
                        "CLUSTER ON"
                    } else {
                        "SET WITHOUT CLUSTER"
                    };
                    return Err(exec_err(
                        "42809",
                        format!(
                            "ALTER action {} cannot be performed on relation \"{}\"",
                            action_name, name
                        ),
                    ));
                }
            }
            // v2.16: CLUSTER state lives in cluster_marks
            // (runtime-only pg_class.indisclustered analogue).
            match index {
                Some(idx) => {
                    let ix = eng
                        .db
                        .find_index(idx, ctx.snap, &ctx.all_xids)
                        .ok_or_else(|| {
                            exec_err("42P01", format!("index \"{}\" does not exist", idx))
                        })?;
                    // The index's stored table key may be the bare
                    // name while this statement addressed the table
                    // schema-qualified (or vice versa) — the
                    // single-namespace keying wart; compare base
                    // names as well as the exact key.
                    if ix.def.table != name
                        && ix.def.table.rsplit('.').next() != name.rsplit('.').next()
                    {
                        return Err(exec_err(
                            "42P01",
                            format!("index \"{}\" for table \"{}\" does not exist", idx, name),
                        ));
                    }
                    eng.db.cluster_marks.insert(name.to_string(), idx.clone());
                }
                None => {
                    eng.db.cluster_marks.remove(name);
                }
            }
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        AlterAction::AlterColumnSetStatistics { name: col, target } => {
            // v2.16: PG19 AT_SetStatistics: the column must exist;
            // the target must be in [-1, 10000] (22023 otherwise,
            // reloptions.c / tablecmds.c bounds).
            let t = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| {
                    exec_err("42P01", format!("relation \"{}\" does not exist", name))
                })?;
            let ci = t.columns.iter().position(|(cn, _)| cn == col);
            let ci = match ci {
                Some(ci) => ci,
                None => {
                    return Err(exec_err(
                        "42703",
                        format!("column \"{}\" of relation \"{}\" does not exist", col, name),
                    ));
                }
            };
            if *target < -1 || *target > 10000 {
                return Err(exec_err(
                    "22023",
                    format!("statistics target {} is out of range", target),
                ));
            }
            // v2.30: actually record the target (v2.16 validated and
            // discarded it). ANALYZE's extended-statistics build
            // consults it: a column at target 0 makes any statistics
            // object touching it uncomputable (PG19 lookup_var_attr_stats
            // returns NULL), and plain per-column stats skip it too.
            let mut next = t.clone();
            next.set_col_stattarget(ci, *target);
            alter_swap(eng, ctx, name, None, next, None)?;
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        AlterAction::AlterColumnSetOptions {
            name: col, options, ..
        } => {
            // v2.16: per-column reloptions (n_distinct,
            // n_distinct_inherited): validated, not modeled.
            let t = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| {
                    exec_err("42P01", format!("relation \"{}\" does not exist", name))
                })?;
            if !t.columns.iter().any(|(cn, _)| cn == col) {
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" of relation \"{}\" does not exist", col, name),
                ));
            }
            for (opt, val) in options {
                match opt.as_str() {
                    "n_distinct" | "n_distinct_inherited" => {
                        if !val.is_empty() && val.parse::<f64>().is_err() {
                            return Err(exec_err(
                                "22023",
                                format!("invalid value for \"{}\": \"{}\"", opt, val),
                            ));
                        }
                    }
                    _ => {
                        return Err(exec_err(
                            "22023",
                            format!("unrecognized parameter \"{}\"", opt),
                        ));
                    }
                }
            }
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        AlterAction::ResetRelOptions { options } => {
            // v2.16: RESET (opt, ...): the table must exist and
            // every named option must be a known reloption.
            // v2.71: the named options are also removed from the
            // stored pg_class.reloptions list; a stored-but-unknown
            // option may be reset (PG19 transformRelOptions).
            let _t = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| {
                    exec_err("42P01", format!("relation \"{}\" does not exist", name))
                })?;
            let key = eng
                .db
                .resolve_table_key(name, ctx.snap, &ctx.all_xids)
                .unwrap_or_else(|| name.to_string());
            apply_reset_rel_reloptions(&mut eng.db, &key, options)?;
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        // v0.11
        AlterAction::OwnerTo { new_owner } => alter_owner_to(eng, ctx, name, new_owner),
        // v1.95: ROW LEVEL SECURITY toggles (PG19 ATExecSetRowSecurity /
        // ATExecForceNoForceRowSecurity via the shared alter_swap).
        // v2.14: {ENABLE|DISABLE} [ALWAYS|REPLICA] TRIGGER.
        AlterAction::SetTriggerEnabled { name: tname, mode } => {
            alter_set_trigger_enabled(eng, ctx, name, tname.as_deref(), *mode, only)
        }
        // v2.19: ENABLE/DISABLE [ALWAYS|REPLICA] RULE (exec/rules.rs).
        AlterAction::SetRuleEnabled { name: rname, mode } => {
            crate::exec::rules::exec_set_rule_enabled(eng, ctx, name, rname, *mode)?;
            Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            })
        }
        AlterAction::EnableRowSecurity => alter_set_rls(eng, ctx, name, Some(true), None),
        AlterAction::DisableRowSecurity => alter_set_rls(eng, ctx, name, Some(false), None),
        AlterAction::ForceRowSecurity => alter_set_rls(eng, ctx, name, None, Some(true)),
        AlterAction::NoForceRowSecurity => alter_set_rls(eng, ctx, name, None, Some(false)),
        // v2.03: REPLICA IDENTITY (PG19 ATExecReplicaIdentity).
        AlterAction::ReplicaIdentity { kind, index } => {
            alter_replica_identity(eng, ctx, name, *kind, index.as_deref())
        }
        // v0.37
        AlterAction::SetStorage { column, mode } => alter_set_storage(eng, ctx, name, column, mode),
        AlterAction::SetCompression { column, mode } => {
            alter_set_compression(eng, ctx, name, column, mode)
        }
        AlterAction::SetRelOptions { options } => alter_set_reloptions(eng, ctx, name, options),
        // v0.69: implemented below (attach_partition).
        AlterAction::AttachPartition { child, bound } => {
            // v2.14 PG19: a partitioned table under an active DML
            // statement in this session cannot be altered (the
            // tab_part_attach case: ATTACH from a statement trigger
            // body of an INSERT into the same table).
            if crate::exec::partition::active_dml_contains(name) {
                return Err(exec_err(
                    "55000",
                    format!(
                        "cannot ALTER TABLE \"{}\" because it is being used by active queries in this session",
                        name
                    ),
                ));
            }
            // v2.36: PG19 ATExecAttachPartition — a foreign table
            // cannot attach under a parent carrying unique indexes.
            if foreign_meta_key(&eng.db, child).is_some()
                && table_has_unique_index(&eng.db, ctx.snap, ctx.own, ctx.session, name)
            {
                let pbase = name.rsplit('.').next().unwrap_or(name);
                let cbase = child.rsplit('.').next().unwrap_or(child);
                let mut e = exec_err(
                    "42809",
                    format!(
                        "cannot attach foreign table \"{}\" as partition of partitioned table \"{}\"",
                        cbase, pbase
                    ),
                );
                e.detail = Some(format!(
                    "Partitioned table \"{}\" contains unique indexes.",
                    pbase
                ));
                return Err(e);
            }
            attach_partition(eng, ctx, name, child, bound)
        }
        // v2.06: DETACH PARTITION (PG19 ATExecDetachPartition).
        AlterAction::DetachPartition { child, mode } => {
            detach_partition(eng, ctx, name, child, *mode)
        }
        // v2.06: ALTER CONSTRAINT (PG19 ATExecAlterConstraint). On a
        // partitioned table the constraint also lives on every
        // partition (PG alters the children too), so propagate like
        // ADD CONSTRAINT does.
        AlterAction::AlterConstraint {
            name: con,
            deferrable,
            initially_deferred,
            enforced,
            inherit,
        } => {
            let res = alter_alter_constraint(
                eng,
                ctx,
                name,
                con,
                *deferrable,
                *initially_deferred,
                *enforced,
                *inherit,
                only,
            );
            if res.is_ok() {
                let children: Vec<String> = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .map(|p| p.children.clone())
                    .unwrap_or_default();
                // v2.15: clones of an FK added to a partitioned root
                // carry per-leaf names ({leaf}_..._fkey), so a child
                // may hold the clone under a DIFFERENT name; PG links
                // them by conparentid and alters all of them. Match
                // by name first, else by FK shape (cols, ref table,
                // ref cols) against the root's constraint.
                let root_fk = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.fks.iter().find(|f| &f.name == con).cloned());
                for child in &children {
                    if eng.db.is_temp_table(ctx.session, child) {
                        continue;
                    }
                    let child_con: Option<String> = eng
                        .db
                        .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
                        .and_then(|t| {
                            if table_has_constraint(t, con) {
                                Some(con.clone())
                            } else if let Some(rf) = &root_fk {
                                t.fks
                                    .iter()
                                    .find(|f| {
                                        f.cols == rf.cols
                                            && f.ref_table == rf.ref_table
                                            && f.ref_cols == rf.ref_cols
                                    })
                                    .map(|f| f.name.clone())
                            } else {
                                None
                            }
                        });
                    if let Some(child_con) = child_con {
                        let child_action = AlterAction::AlterConstraint {
                            name: child_con,
                            deferrable: *deferrable,
                            initially_deferred: *initially_deferred,
                            enforced: *enforced,
                            // v2.43: inheritability is handled at the
                            // top level (it walks the subtree itself);
                            // partition-child clones only mirror the
                            // deferrable/enforced attributes.
                            inherit: None,
                        };
                        // v2.55: propagation is exempt from the
                        // 55000 derived-from refusal.
                        let prev_flag = ALTER_CONSTRAINT_PROPAGATING.with(|c| c.replace(true));
                        let r = exec_alter(eng, ctx, child, std::slice::from_ref(&child_action));
                        ALTER_CONSTRAINT_PROPAGATING.with(|c| c.set(prev_flag));
                        r?;
                    }
                }
            }
            res
        }
        // v2.06: ADD PRIMARY KEY USING INDEX.
        AlterAction::AddPrimaryKeyUsingIndex {
            index,
            name: con_name,
        } => alter_add_primary_key_using_index(eng, ctx, name, index, con_name.as_deref()),
        // v2.07: ADD UNIQUE USING INDEX.
        AlterAction::AddUniqueUsingIndex {
            index,
            name: con_name,
        } => alter_add_unique_using_index(eng, ctx, name, index, con_name.as_deref()),
        // v0.96: table inheritance (PG19).
        AlterAction::Inherit { parent } => alter_inherit(eng, ctx, name, parent, true),
        AlterAction::NoInherit { parent } => alter_inherit(eng, ctx, name, parent, false),
    }
}

/// v1.96: ALTER TABLE name OF TYPE type_name — validate USAGE on
/// the type and that the table's columns match the composite
/// type's fields exactly (PG19 check_of_type).
pub(crate) fn alter_of_type(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    type_name: &str,
) -> Result<ExecResult, ExecError> {
    check_type_usage(eng, ctx, type_name)?;
    let st = match eng.db.find_type(type_name) {
        Some(st) => st,
        None => {
            return Err(exec_err(
                "42704",
                format!("type \"{}\" does not exist", type_name),
            ));
        }
    };
    let fields = match &st.composite {
        Some(f) => f.clone(),
        None => {
            return Err(exec_err(
                "42809",
                format!("type \"{}\" is not a composite type", type_name),
            ));
        }
    };
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?;
    // PG19 ATExecAlterOfType: a table with inheritance parents
    // cannot become a typed table (42809).
    if !t.inherits.is_empty() {
        return Err(exec_err("42809", "typed tables cannot inherit".to_string()));
    }
    let matches = t.columns.len() == fields.len()
        && t.columns
            .iter()
            .zip(fields.iter())
            .all(|((cn, ct), (fn_, ft, _))| cn == fn_ && ct == ft);
    if !matches {
        return Err(exec_err(
            "42804",
            format!("table \"{}\" does not match type \"{}\"", name, type_name),
        ));
    }
    // v2.54: record the association (CREATE TABLE OF does the
    // same) so the typed-table guards and NOT OF see it.
    eng.db
        .typed_tables
        .insert(name.to_string(), type_name.to_string());
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.54: ALTER TABLE name NOT OF — dissociate a typed table from
/// its type (PG19 ATExecAlterOfType's mirror; 42809 when the table
/// is not typed).
pub(crate) fn alter_not_of_type(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
) -> Result<ExecResult, ExecError> {
    let _ = ctx;
    if eng.db.typed_tables.remove(name).is_none() {
        return Err(exec_err(
            "42809",
            format!("\"{}\" is not a typed table", name),
        ));
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v1.96: ALTER COLUMN c TYPE t — change the column's type
/// (USAGE on a named type is required); stored values are widened
/// in place for the int family, other values ride the dynamic
/// value representation unchanged.
#[allow(clippy::too_many_arguments)]
/// v1.97: ALTER COLUMN TYPE partition-tree propagation entry —
/// the child change is parent-driven, so the inherited-column
/// guard is bypassed (PG19 recursion into partitions).
#[allow(clippy::too_many_arguments)]
pub(crate) fn alter_column_type_tree(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    col_type: &ColType,
    named_type: Option<&str>,
    using_expr: Option<&crate::sql::Expr>,
) -> Result<ExecResult, ExecError> {
    let res = alter_column_type_ext(
        eng, ctx, name, col, col_type, named_type, using_expr, false, true,
    )?;
    let children: Vec<String> = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .and_then(|t| t.partition.as_ref())
        .map(|p| p.children.clone())
        .unwrap_or_default();
    for child in &children {
        if eng.db.is_temp_table(ctx.session, child) {
            continue;
        }
        alter_column_type_tree(eng, ctx, child, col, col_type, named_type, using_expr)?;
    }
    Ok(res)
}

/// v2.69 (cluster B2): does the named type `named` contain the
/// rowtype of table `target` ( PG19 CheckAttributeType recursion)?
/// Walks array wrappers, domain bases, CREATE TYPE composites and
/// table rowtypes (the last two via composite_type_contains).
pub(crate) fn type_contains_rowtype(eng: &Engine, named: &str, target: &str) -> bool {
    fn strip<'a>(mut n: &'a str) -> &'a str {
        n = n.rsplit('.').next().unwrap_or(n).trim();
        while let Some(s) = n.strip_suffix("[]") {
            n = s.trim();
        }
        n
    }
    fn walk(eng: &Engine, named: &str, target: &str, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        let base = strip(named);
        let tgt = strip(target);
        if base == tgt {
            return true;
        }
        if crate::exec::ddl_types::composite_type_contains(&eng.db, base, tgt, 0) {
            return true;
        }
        if let Some(st) = eng.db.find_type(base) {
            if let Some(dom) = &st.domain {
                if let Some(bn) = &dom.base_named {
                    if walk(eng, bn, target, depth + 1) {
                        return true;
                    }
                }
                if let Some(bd) = &dom.base_domain {
                    if walk(eng, bd, target, depth + 1) {
                        return true;
                    }
                }
            }
        }
        false
    }
    walk(eng, named, target, 0)
}

pub(crate) fn alter_column_type(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    col_type: &ColType,
    named_type: Option<&str>,
    using_expr: Option<&crate::sql::Expr>,
) -> Result<ExecResult, ExecError> {
    alter_column_type_ext(
        eng, ctx, name, col, col_type, named_type, using_expr, false, false,
    )
}

/// v2.36/v2.56: PG19 find_composite_type_dependencies — a column
/// of any relation typed by THIS relation's row type blocks
/// ALTER COLUMN TYPE and SET EXPRESSION (0A000; foreign-table
/// wording when the target is a foreign table). Only direct
/// column uses are modeled; PG also recurses through views and
/// composite types.
pub(crate) fn check_rowtype_dependents(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
) -> Result<(), ExecError> {
    let target_key = eng.db.table_storage_key(name);
    let mut keys: Vec<String> = eng.db.tables.keys().cloned().collect();
    keys.sort();
    for uname in &keys {
        let Some(u) = eng
            .db
            .find_table(uname, ctx.snap, &ctx.all_xids, ctx.session)
        else {
            continue;
        };
        for (ci, (cname, _)) in u.columns.iter().enumerate() {
            let Some(cn) = u.composite_types.get(ci).and_then(|o| o.as_ref()) else {
                continue;
            };
            // A name that resolves in the type registry is a
            // standalone type use, not a row-type use (the
            // cast path's precedence).
            if eng.db.find_type(cn).is_some() {
                continue;
            }
            if eng.db.table_storage_key(cn) == target_key
                && eng
                    .db
                    .find_table(cn, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some()
            {
                let tbase = target_key.rsplit('.').next().unwrap_or(&target_key);
                let ubase = uname.rsplit('.').next().unwrap_or(uname);
                return Err(exec_err(
                    "0A000",
                    if foreign_meta_key(&eng.db, name).is_some() {
                        format!(
                            "cannot alter foreign table \"{}\" because column \"{}.{}\" uses its row type",
                            tbase, ubase, cname
                        )
                    } else {
                        format!(
                            "cannot alter table \"{}\" because column \"{}.{}\" uses its row type",
                            tbase, ubase, cname
                        )
                    },
                ));
            }
        }
    }
    Ok(())
}

/// v1.97: `bypass_typed` serves ALTER TYPE ... CASCADE propagation
/// into typed tables (the OF type itself ordered the change).
#[allow(clippy::too_many_arguments)]
pub(crate) fn alter_column_type_ext(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    col_type: &ColType,
    named_type: Option<&str>,
    using_expr: Option<&crate::sql::Expr>,
    bypass_typed: bool,
    bypass_inherited: bool,
) -> Result<ExecResult, ExecError> {
    if let Some(n) = named_type {
        check_type_usage(eng, ctx, n)?;
    }
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let idx = t
        .columns
        .iter()
        .position(|(n, _)| n == col)
        .ok_or_else(|| {
            exec_err(
                "42703",
                format!("column \"{}\" of relation \"{}\" does not exist", col, name),
            )
        })?;
    // v2.36: PG19 — a USING clause forces a table rewrite, which a
    // foreign table cannot undergo (42809 "\"ft\" is not a table").
    // This fires both for the direct ALTER FOREIGN TABLE form and
    // when a parent's ALTER COLUMN TYPE propagates into a foreign
    // inheritance/partition child.
    if using_expr.is_some() {
        if foreign_meta_key(&eng.db, name).is_some() {
            let base = name.rsplit('.').next().unwrap_or(name);
            return Err(exec_err("42809", format!("\"{}\" is not a table", base)));
        }
        // PG19 recurses into every inheritance/partition
        // descendant; the rewrite of a foreign descendant fails
        // the same way (the fd_pt1/ft2 case in foreign_data).
        let mut stack: Vec<String> = vec![name.to_string()];
        let mut seen: Vec<String> = Vec::new();
        while let Some(cur) = stack.pop() {
            if seen.contains(&cur) {
                continue;
            }
            seen.push(cur.clone());
            let mut kids: Vec<String> = direct_inheritance_children(eng, ctx, &cur);
            if let Some(t) = eng
                .db
                .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
            {
                if let Some(p) = &t.partition {
                    kids.extend(p.children.iter().cloned());
                }
            }
            for k in kids {
                if foreign_meta_key(&eng.db, &k).is_some() {
                    let base = k.rsplit('.').next().unwrap_or(&k).to_string();
                    return Err(exec_err("42809", format!("\"{}\" is not a table", base)));
                }
                stack.push(k);
            }
        }
    }
    // v2.15: PG19 resolves the target type (typenameTypeId) — an
    // unknown named type is 42704, not a Composite placeholder.
    // (The pre-fix code recorded the name and silently retyped the
    // column, corrupting later FK validation against the table.)
    if let Some(n) = named_type {
        let base = n
            .rsplit('.')
            .next()
            .unwrap_or(n)
            .trim()
            .trim_end_matches("[]")
            .split('(')
            .next()
            .unwrap_or(n)
            .trim();
        // v2.69 (cluster B2): a table's rowtype is a type too (PG19
        // typenameTypeId resolves reltypes) — without this, ALTER
        // TYPE to a composite-typed table's rowtype died 42704
        // before the recursion check below could fire 42P16.
        if crate::sql::coltype_by_name(base).is_err()
            && !eng.db.types.contains_key(base)
            && eng
                .db
                .find_table(base, ctx.snap, &ctx.all_xids, ctx.session)
                .is_none()
        {
            return Err(exec_err(
                "42704",
                format!("type \"{}\" does not exist", base),
            ));
        }
    }
    // v1.96 finishing pass: typed tables cannot change column
    // types (the OF type owns the column definitions).
    if !bypass_typed && eng.db.typed_tables.contains_key(name) {
        return Err(exec_err(
            "42P16",
            "cannot alter column type of typed table".to_string(),
        ));
    }
    // v2.36: PG19 find_composite_type_dependencies (extracted to
    // a helper in v2.56 so SET EXPRESSION shares the check).
    check_rowtype_dependents(eng, ctx, name)?;
    // v1.97: PG19 ATExecAlterColumnType — a column inherited from
    // a parent (inheritance or partition tree) cannot be altered
    // directly in the child (42P16). Parent-driven propagation
    // passes bypass_inherited.
    if !bypass_inherited && ancestor_has_column(eng, ctx, &t, col) {
        return Err(exec_err(
            "42P16",
            format!("cannot alter inherited column \"{}\"", col),
        ));
    }
    // v1.96 finishing pass: PG19 ATExecAlterColumnType guards.
    // The partition-key check runs only on partition ROOTS:
    // attached partitions store the key in PARENT column
    // coordinates, so a positional check on a child whose columns
    // are reordered would false-fire (at_partitioned/at_part_2).
    // (Alter on an intermediate sub-partitioned table named
    // directly is a documented narrowing.)
    {
        if let Some(p) = &t.partition {
            // v2.15: columns referenced by a partition-key
            // EXPRESSION count too (RANGE (a, (a+b+1)) guards b).
            let key_hit = p.key.iter().any(|k| {
                if k.expr.is_none() {
                    k.col == idx
                } else if let Some(e) = &k.expr {
                    let mut refs = Vec::new();
                    crate::sql::collect_col_refs(e, &mut refs);
                    refs.iter().any(|(_, n)| n == col)
                } else {
                    false
                }
            });
            if p.parent.is_none() && key_hit {
                return Err(exec_err(
                    "0A000",
                    format!(
                        "cannot alter column \"{}\" because it is part of the partition key of relation \"{}\"",
                        col, name
                    ),
                ));
            }
        }
    }
    // v1.97: PG19 — the column may not be a partition-key column
    // of any descendant partitioned table either (e.g. altering
    // list_parted2.b fails because part_5 is partitioned on b).
    {
        for dname in partition_descendants(eng, ctx, name) {
            if let Some(dt) = eng
                .db
                .find_table(&dname, ctx.snap, &ctx.all_xids, ctx.session)
            {
                if let Some(p) = &dt.partition {
                    // Key column indexes are in the coordinates of
                    // the table that DEFINES the key: the descendant
                    // itself when it is partitioned, otherwise its
                    // partition parent (whose column order may
                    // differ — at_part_2 stores (b, a)).
                    let is_key = p.key.iter().any(|k| {
                        if let Some(e) = &k.expr {
                            // v2.15: expression key entries guard
                            // every column they reference.
                            let mut refs = Vec::new();
                            crate::sql::collect_col_refs(e, &mut refs);
                            return refs.iter().any(|(_, n)| n == col);
                        }
                        let key_col_name = if p.is_partitioned {
                            dt.columns.get(k.col).map(|(cn, _)| cn.clone())
                        } else if let Some(pname) = &p.parent {
                            eng.db
                                .find_table(pname, ctx.snap, &ctx.all_xids, ctx.session)
                                .and_then(|pt| pt.columns.get(k.col).map(|(cn, _)| cn.clone()))
                        } else {
                            dt.columns.get(k.col).map(|(cn, _)| cn.clone())
                        };
                        key_col_name.as_deref() == Some(col)
                    });
                    if is_key {
                        return Err(exec_err(
                            "42P16",
                            format!(
                                "cannot alter column \"{}\" because it is part of the partition key of relation \"{}\"",
                                col, dname
                            ),
                        ));
                    }
                }
            }
        }
    }
    if let Some(u) = using_expr {
        let mut refs = Vec::new();
        crate::sql::collect_col_refs(u, &mut refs);
        if refs.iter().any(|(_, n)| n == "*") {
            return Err(exec_err(
                "0A000",
                "whole-row references are disallowed in ALTER TABLE ALTER COLUMN TYPE USING"
                    .to_string(),
            ));
        }
    }
    if let Some(n) = named_type {
        if crate::exec::ddl_types::composite_type_contains(&eng.db, n, name, 0) {
            return Err(exec_err(
                "42P16",
                format!("composite type {} cannot be made a member of itself", name),
            ));
        }
    }
    {
        // v2.43: PG19's attinhcount > numparents guard (see
        // inherited_column_blocker). The pre-v2.43 version compared
        // the other parents' CURRENT types against the NEW type,
        // which false-fired on diamond hierarchies whose other
        // parents are themselves descendants of the altered table
        // (inherit.sql a/b/c/d). The guard is a top-level check:
        // parent-driven propagation (bypass_inherited) must not
        // re-run it per child, where the child's other parents are
        // outside the child's own subtree by construction.
        if !bypass_inherited {
            if let Some(blocked) = inherited_column_blocker(eng, ctx, name, col) {
                return Err(exec_err(
                    "42P16",
                    format!(
                        "cannot alter inherited column \"{}\" of relation \"{}\"",
                        col, blocked
                    ),
                ));
            }
        }
    }
    let mut next = t.clone();
    next.columns[idx].1 = *col_type;
    // v2.69 (cluster B5): apply the action's COLLATE clause (PG19
    // ATExecAlterColumnType sets attcollation with the type change).
    {
        let collate = ALTER_TYPE_COLLATE.with(|c| {
            c.borrow().as_ref().and_then(|(tn, cn, coll)| {
                if tn == name && cn == col {
                    Some(coll.clone())
                } else {
                    None
                }
            })
        });
        if let Some(cn) = collate {
            crate::exec::collate::validate_collation_name(&eng.db, &cn)?;
            if !crate::sql::col_type_collatable(col_type, named_type) {
                return Err(exec_err(
                    "42804",
                    format!(
                        "collations are not supported by type {}",
                        crate::sql::col_type_pg_name(col_type, named_type)
                    ),
                ));
            }
            next.set_col_collation(idx, Some(cn));
        }
    }
    if idx < next.composite_types.len() {
        next.composite_types[idx] = None;
    }
    if idx < next.domain_types.len() {
        next.domain_types[idx] = None;
    }
    let named_is_domain = match named_type {
        Some(n) => match eng.db.find_type(n) {
            Some(st) if st.domain.is_some() => {
                if idx < next.domain_types.len() {
                    next.domain_types[idx] = Some(n.to_string());
                }
                true
            }
            _ => {
                if idx < next.composite_types.len() {
                    next.composite_types[idx] = Some(n.to_string());
                }
                false
            }
        },
        None => false,
    };
    // v2.56: PG19 ATExecAlterColumnType generated-column guards.
    {
        // A base column used by a generation expression cannot be
        // retyped (0A000 with DETAIL naming the generated column).
        for (j, g) in t.gen_cols.iter().enumerate() {
            if j == idx {
                continue;
            }
            let Some((gexpr, _)) = g else { continue };
            let mut refs = Vec::new();
            crate::sql::collect_col_refs(gexpr, &mut refs);
            if refs.iter().any(|(_, r)| r.eq_ignore_ascii_case(col)) {
                return Err(exec_err_detail(
                    "0A000",
                    "cannot alter type of a column used by a generated column",
                    format!(
                        "Column \"{}\" is used by generated column \"{}\".",
                        col, t.columns[j].0
                    ),
                ));
            }
        }
        // The generated column itself: USING is banned, and a
        // VIRTUAL generated column cannot take a domain type.
        if let Some((_, stored)) = t.gen_cols.get(idx).cloned().flatten() {
            if using_expr.is_some() {
                return Err(exec_err_detail(
                    "0A000",
                    "cannot specify USING when altering type of generated column",
                    format!("Column \"{}\" is a generated column.", col),
                ));
            }
            if !stored && named_is_domain {
                return Err(exec_err(
                    "0A000",
                    format!(
                        "virtual generated column \"{}\" cannot have a domain type",
                        col
                    ),
                ));
            }
        }
    }
    // v2.15: PG19 recreates the FK constraints over an altered
    // column, re-running the type-compatibility check (42804) —
    // e.g. comment_test_child (text) referencing comment_test.id
    // errors when id is altered back to int. Check both directions
    // against the prospective table image.
    {
        let incompatible = |fk: &FkDef| {
            exec_err(
                "42804",
                format!(
                    "foreign key constraint \"{}\" cannot be implemented",
                    fk.name
                ),
            )
        };
        // This table as the referencing (child) side.
        for fk in &next.fks {
            if fk.cols.iter().any(|c| c == col) {
                if let Some(parent) =
                    eng.db
                        .find_table(&fk.ref_table, ctx.snap, &ctx.all_xids, ctx.session)
                {
                    if !crate::exec::partition::fk_types_compatible(eng, &next, fk, parent) {
                        return Err(incompatible(fk));
                    }
                }
            }
        }
        // This table as the referenced (parent) side.
        let mut tnames: Vec<String> = eng.db.tables.keys().cloned().collect();
        if let Some(tm) = eng.db.temp_tables.get(&ctx.session) {
            tnames.extend(tm.keys().cloned());
        }
        for tname in &tnames {
            let Some(ct) = eng
                .db
                .find_table(tname, ctx.snap, &ctx.all_xids, ctx.session)
            else {
                continue;
            };
            for fk in &ct.fks {
                if fk.ref_table != name {
                    continue;
                }
                let meta = TableMeta::of(&next);
                let Ok(ref_cols) = crate::exec::constraint::fk_ref_cols(&meta, fk) else {
                    continue;
                };
                if !ref_cols.iter().any(|c| c == col) {
                    continue;
                }
                if !crate::exec::partition::fk_types_compatible(eng, ct, fk, &next) {
                    return Err(incompatible(fk));
                }
            }
        }
    }
    // v1.96 finishing pass: PG19 rewrites the table — the USING
    // expression (or the assignment cast) is applied to every live
    // row and the rewritten rows are revalidated against the new
    // definition (NOT NULL / CHECK / domain / UNIQUE). The previous
    // implementation only widened int-family values in place, so
    // statements PG rejects (e.g. a USING that collapses a UNIQUE
    // column to a constant) silently succeeded.
    let schema: Vec<QCol> = t
        .columns
        .iter()
        .map(|(n, ty)| QCol {
            qual: name.to_string(),
            name: n.clone(),
            ty: ty.clone(),
            hidden: false,
            src_ord: 0,
        })
        .collect();
    let meta_new = TableMeta::of(&next);
    let mut new_rows: Vec<crate::storage::RowVersion> = Vec::with_capacity(t.rows.len());
    let mut live_new: Vec<Vec<Value>> = Vec::new();
    // v2.69 (cluster B1): multi-action ALTER conversions precomputed
    // against the original table image by exec_alter_flags.
    let precomp: Option<Vec<Value>> = ALTER_TYPE_PRECOMPUTED.with(|c| {
        c.borrow()
            .get(&(name.to_string(), col.to_string()))
            .cloned()
    });
    for (row_idx, rv) in t.rows.iter().enumerate() {
        let mut cells = rv.values.to_vec();
        if !row_visible(rv, ctx.snap, &ctx.all_xids) {
            // Dead versions keep the historical widening-only map.
            if let Some(v) = cells.get_mut(idx) {
                *v = match (&*v, col_type) {
                    (Value::Int(i), ColType::BigInt) => Value::BigInt(*i),
                    (Value::SmallInt(i), ColType::Int) => Value::Int(*i as i64),
                    (Value::SmallInt(i), ColType::BigInt) => Value::BigInt(*i as i64),
                    (other, _) => other.clone(),
                };
            }
            new_rows.push(crate::storage::RowVersion {
                values: crate::storage::Row::new(cells),
                ..rv.clone()
            });
            continue;
        }
        if let Some(cell) = cells.get_mut(idx) {
            let old = cell.clone();
            let converted = if let Some(pc) = &precomp {
                // Row order is stable across the actions of one
                // ALTER statement (type changes and column drops do
                // not insert or remove rows), so the precomputed
                // value for this row position is authoritative.
                pc.get(row_idx).cloned().unwrap_or(old.clone())
            } else if let Some(u) = using_expr {
                let mut lock_ids = Vec::new();
                let mut q = Q {
                    eng: &mut *eng,
                    snap: ctx.snap,
                    own: ctx.own,
                    all_xids: ctx.all_xids.clone(),
                    session: ctx.session,
                    role: ctx.role,
                    read_only: false,
                    depth: 0,
                    lock_ids: &mut lock_ids,
                    ctes: Vec::new(),
                    wctx: None,
                    srf_vals: Vec::new(),
                    grouping_union: None,
                    grouping_frame: Vec::new(),
                    priv_scopes: Vec::new(),
                    priv_role_override: None,
                    hashed_exists: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    immutable_fn_cache: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    plan_fold_memo: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    hashed_in: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                    pending_updates: None,
                    write: None,
                };
                let frame = Scope {
                    schema: &schema,
                    row: &rv.values,
                    prov: None,
                };
                let v = eval_expr(&mut q, &[frame], u)?;
                if matches!(v, Value::Null) {
                    v
                } else if named_is_domain {
                    eval_cast_named(&mut q, &v, named_type.unwrap())?
                } else if named_type.is_some() {
                    v
                } else {
                    eval_cast(&v, *col_type)?
                }
            } else if matches!(old, Value::Null) || named_type.is_some() {
                old
            } else {
                eval_cast(&old, *col_type)?
            };
            *cell = converted;
        }
        live_new.push(cells.clone());
        // v1.97: stamp the rewritten live version with the current
        // write xid (like ADD/DROP COLUMN's RowVersion::plain) — the
        // commit-time WAL conversion (own_row) only logs row versions
        // whose xmin is the committing transaction, so a plain clone
        // (old xmin) silently lost the row on WAL replay.
        new_rows.push(crate::storage::RowVersion {
            values: crate::storage::Row::new(cells),
            xmin: ctx.write_xid,
            xmax: 0,
            ..rv.clone()
        });
    }
    // Revalidate the rewritten live rows.
    for values in &live_new {
        check_row_constraints(
            eng,
            ctx.snap,
            ctx.own,
            ctx.session,
            ctx.role,
            &meta_new,
            name,
            values,
        )?;
    }
    for def in next.uniques.iter().chain(next.pkey.iter()) {
        let positions: Vec<usize> = def
            .cols
            .iter()
            .map(|c| next.column_index(c).unwrap_or(usize::MAX))
            .collect();
        if positions.contains(&usize::MAX) {
            continue;
        }
        let mut seen: Vec<IndexKey> = Vec::new();
        for values in &live_new {
            let key = IndexKey(
                positions
                    .iter()
                    .map(|&p| values.get(p).cloned().unwrap_or(Value::Null))
                    .collect(),
            );
            // PG: NULLs are distinct in unique constraints, unless
            // NULLS NOT DISTINCT (v2.08).
            if !def.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue;
            }
            if seen.contains(&key) {
                return Err(exec_err(
                    "23505",
                    format!(
                        "duplicate key value violates unique constraint \"{}\"",
                        def.name
                    ),
                ));
            }
            seen.push(key);
        }
    }
    // v2.28: PG19 sequence.c — ALTER COLUMN TYPE on an identity
    // column retypes the backing sequence (seqtypid follows the
    // column); a non-integer target type is 22023. Only the OWNING
    // table retypes (partition children share the parent's seq).
    let identity_seq: Option<(String, crate::sql::SeqType)> = if t.identity_at(idx) != 0 {
        let st = match col_type {
            ColType::SmallInt => crate::sql::SeqType::SmallInt,
            ColType::Int => crate::sql::SeqType::Integer,
            ColType::BigInt => crate::sql::SeqType::BigInt,
            _ => {
                return Err(exec_err(
                    "22023",
                    "identity column type must be smallint, integer, or bigint".to_string(),
                ));
            }
        };
        match t.defaults.get(idx).and_then(|d| d.as_ref()) {
            Some(crate::sql::DefaultExpr::Nextval(sn)) => Some((sn.clone(), st)),
            _ => None,
        }
    } else {
        None
    };
    alter_swap(eng, ctx, name, None, next, Some(new_rows))?;
    // v2.30: PG19 drops the column's statistics on a type change
    // (RemoveStatistics in ATExecAlterColumnType) and invalidates
    // the built payloads of extended statistics objects that
    // reference the column; the objects themselves survive and
    // rebuild at the next ANALYZE.
    {
        if let Some(ts) = eng.db.stats.get_mut(name) {
            ts.cols.remove(col);
        }
        if let Some(ts) = eng.db.stats_inh.get_mut(name) {
            ts.cols.remove(col);
        }
        let attnum = idx as u16 + 1;
        let base = stats_base_name(name);
        for o in eng.db.ext_stats.iter_mut() {
            if stats_base_name(&o.table) != base {
                continue;
            }
            let refs = o.items.iter().any(|it| match it {
                crate::storage::ExtStatItem::Column(a) => *a == attnum,
                crate::storage::ExtStatItem::Expr(_, e) => {
                    let mut hit = false;
                    walk_expr(e, &mut |x| {
                        if let crate::sql::Expr::Column { name: cn, .. } = x {
                            if cn == col {
                                hit = true;
                            }
                        }
                    });
                    hit
                }
            });
            if refs {
                o.data = crate::storage::ExtStatData::default();
                o.data_inh = None;
            }
        }
    }
    if let Some((seq_name, st)) = identity_seq {
        let owns = eng
            .db
            .find_sequence(&seq_name, ctx.snap, ctx.own)
            .is_some_and(|sq| {
                sq.owned_by
                    .as_ref()
                    .is_some_and(|(ot, oc, _)| ot == name && oc == col)
            });
        if owns {
            if let Some(live) = eng.db.find_sequence(&seq_name, ctx.snap, ctx.own).cloned() {
                let prev = live.clone();
                let mut next_seq = live;
                next_seq.seq_type = st;
                // Version supersede, mirroring exec_alter_sequence:
                // the old version is dropped at this xid and the new
                // one is created at it.
                next_seq.created_xmin = ctx.own;
                next_seq.dropped_xmax = 0;
                if let Some(versions) = eng.db.sequences.get_mut(&seq_name) {
                    if let Some(cur) = versions
                        .iter_mut()
                        .find(|sq| crate::storage::seq_visible(sq, ctx.snap, ctx.own))
                    {
                        cur.dropped_xmax = ctx.own;
                    }
                }
                // Keep bounds inside the new type's range (PG keeps
                // explicit bounds; the type defaults are the only
                // out-of-range case the regress suite exercises).
                let (dmin, dmax) = crate::exec::seq::seq_type_defaults_pub(st, next_seq.increment);
                if next_seq.max_value > dmax {
                    next_seq.max_value = dmax;
                }
                if next_seq.min_value < dmin {
                    next_seq.min_value = dmin;
                }
                eng.db
                    .sequences
                    .get_mut(&seq_name)
                    .expect("sequence visible")
                    .push(next_seq);
                ctx.writes.push(crate::storage::WriteOp::AlterSequence {
                    name: seq_name.clone(),
                    prev,
                });
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn alter_add_column(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    col_type: &ColType,
    // v1.93: declared bit typmod for the new column, if any.
    bit_typmod: Option<(i32, bool)>,
    not_null: bool,
    default: &Option<DefaultExpr>,
    serial: Option<SerialKind>,
    compression: &Option<String>,
    checks: &[CheckDef],
    uniques: &[UniqueDef],
    pkey: &Option<UniqueDef>,
    fks: &[FkDef],
    // v2.21: the new column's COLLATE, if any.
    collate: Option<&str>,
    // v2.28: GENERATED ... AS IDENTITY on the new column.
    identity: Option<(bool, crate::sql::SequenceOpts)>,
    // v2.47: GENERATED ALWAYS AS (expr) STORED|VIRTUAL.
    generated: Option<(crate::sql::Expr, bool)>,
) -> Result<ExecResult, ExecError> {
    alter_add_column_ext(
        eng,
        ctx,
        name,
        col,
        col_type,
        bit_typmod,
        not_null,
        default,
        serial,
        compression,
        checks,
        uniques,
        pkey,
        fks,
        false,
        collate,
        identity,
        None,
        generated,
    )
}

/// v1.97: `bypass_typed` serves ALTER TYPE ... CASCADE propagation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn alter_add_column_ext(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    col_type: &ColType,
    bit_typmod: Option<(i32, bool)>,
    not_null: bool,
    default: &Option<DefaultExpr>,
    serial: Option<SerialKind>,
    compression: &Option<String>,
    checks: &[CheckDef],
    uniques: &[UniqueDef],
    pkey: &Option<UniqueDef>,
    fks: &[FkDef],
    bypass_typed: bool,
    // v2.21: the new column's COLLATE, if any.
    collate: Option<&str>,
    // v2.28: identity on the new column + a shared backing sequence
    // name for partition propagation (None = create a fresh one).
    identity: Option<(bool, crate::sql::SequenceOpts)>,
    identity_seq: Option<String>,
    // v2.47: GENERATED ALWAYS AS (expr) STORED|VIRTUAL on the new
    // column. Existing rows are backfilled by evaluating the
    // generation expression (this engine materializes both kinds on
    // write, so ADD COLUMN is a rewrite like PG's STORED case).
    generated: Option<(crate::sql::Expr, bool)>,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?;
    // v1.96 finishing pass: PG19 forbids this on typed tables
    // (the column set is owned by the OF type).
    if !bypass_typed && eng.db.typed_tables.contains_key(name) {
        return Err(exec_err(
            "42P16",
            "cannot add column to typed table".to_string(),
        ));
    }
    if t.column_index(col).is_some() {
        return Err(exec_err(
            "42701",
            format!("column \"{}\" of relation \"{}\" already exists", col, name),
        ));
    }
    // v2.27: PG19 — the new column's constraint names must not
    // collide with constraints the table already carries
    // (constraints.sql: ADD COLUMN b ... CONSTRAINT
    // notnull_tbl1_a_not_null NOT NULL -> "constraint ... for
    // relation ... already exists"). This check was missing; the
    // schedule harness's group alignment masked the divergence
    // until the not-null adopt path made the state exact.
    {
        let mut names: Vec<&str> = Vec::new();
        names.extend(checks.iter().map(|c| c.name.as_str()));
        names.extend(uniques.iter().map(|u| u.name.as_str()));
        if let Some(pk) = pkey {
            names.push(pk.name.as_str());
        }
        names.extend(fks.iter().map(|f| f.name.as_str()));
        for n in names {
            if !n.is_empty() && table_has_constraint(t, n) {
                return Err(exec_err(
                    "42710",
                    format!(
                        "constraint \"{}\" for relation \"{}\" already exists",
                        n, name
                    ),
                ));
            }
        }
    }
    // v0.77: temp tables have no global indexes; a shadowed permanent
    // table's index entries must never be touched by the row rewrite
    // below (row ids are globally unique so it would be a no-op, but
    // say what we mean).
    let is_temp = eng.db.is_temp_table(ctx.session, name);
    // Validate the default and check expressions up front.
    if let Some(d) = default {
        if let DefaultExpr::Expr(e) = d {
            validate_constraint_expr(e, "DEFAULT").map_err(sql_err)?;
        }
    }
    for c in checks {
        validate_constraint_expr(&c.expr, "CHECK").map_err(sql_err)?;
    }
    let has_rows = t
        .rows
        .iter()
        .any(|r| row_visible(r, ctx.snap, &ctx.all_xids));
    if not_null && default.is_none() && has_rows && identity.is_none() && generated.is_none() {
        return Err(exec_err(
            "23502",
            format!("column \"{}\" contains null values", col),
        ));
    }
    let mut next = t.clone();
    next.columns.push((col.to_string(), col_type.clone()));
    // v2.21: store the new column's collation (validating the name
    // and the type, as ATExecAddColumn does).
    if let Some(cn) = collate {
        crate::exec::collate::validate_collation_name(&eng.db, cn)?;
        if !crate::sql::col_type_collatable(col_type, None) {
            return Err(exec_err(
                "42804",
                format!(
                    "collations are not supported by type {}",
                    crate::sql::col_type_pg_name(col_type, None)
                ),
            ));
        }
        let idx = next.columns.len() - 1;
        next.set_col_collation(idx, Some(cn.to_string()));
    }
    // v2.03: keep generated-column metadata parallel to `columns`.
    if next.gen_cols.len() < next.columns.len() {
        next.gen_cols.push(None);
    }
    // v2.47: record the new column's generation expression (the
    // fill loop below evaluates it for existing rows via
    // compute_generated_columns over `next_meta`).
    if let Some(g) = &generated {
        let idx = next.columns.len() - 1;
        if next.gen_cols.len() <= idx {
            next.gen_cols.resize(idx + 1, None);
        }
        next.gen_cols[idx] = Some(g.clone());
        // Same expression rules as CREATE TABLE (immutable, own
        // non-generated columns only). v2.56: named types of the
        // existing columns ride along for the virtual-column
        // user-defined-type ban.
        let named: Vec<Option<String>> = (0..next.columns.len())
            .map(|i| {
                named_type_at(
                    &next.domain_types,
                    &next.composite_types,
                    &next.enum_types,
                    i,
                )
            })
            .collect();
        validate_generated_expr_for_add(eng, &next.columns, &next.gen_cols, &named, !g.1, &g.0)?;
    }
    // v2.28: keep identity metadata parallel to `columns`.
    while next.identity.len() < next.columns.len() - 1 {
        next.identity.push(0);
    }
    next.identity.push(match &identity {
        Some((always, _)) => {
            if *always {
                b'a'
            } else {
                b'd'
            }
        }
        None => 0,
    });
    // v1.93: keep the declared bit typmods parallel to `columns`
    // (padding a short vec like col_compression below).
    if next.bit_typmods.len() < next.columns.len() - 1 {
        next.bit_typmods.resize(next.columns.len() - 1, None);
    }
    next.bit_typmods.push(bit_typmod);
    // v1.41: the new column gets the next never-reused attnum (PG19
    // ATExecAddColumn: max(all attnums, incl. dropped)+1).
    next.attnums.push(next.next_attnum);
    next.next_attnum += 1;
    // v0.37: keep the per-column TOAST storage parallel to `columns`.
    next.col_storage.push(col_type.default_toast_storage());
    // v0.41: validate the COMPRESSION option like CREATE TABLE does.
    let method = parse_column_compression(col_type, compression.as_deref())?;
    if next.col_compression.len() < next.columns.len() - 1 {
        next.col_compression.resize(next.columns.len() - 1, None);
    }
    next.col_compression.push(method);
    next.not_null.push(not_null);
    // v2.27: the new column's locality — local when addressed
    // directly, inherited when this ADD arrived by propagation.
    {
        let idx = next.columns.len() - 1;
        let propagating = ADD_COLUMN_PROPAGATING.with(|c| c.get());
        next.set_att_local(idx, !propagating);
        next.set_nn_local(idx, !propagating);
    }
    // v0.65: ALTER TABLE ... ADD COLUMN <serial> creates the backing
    // sequence (PG19 supports this via generateSerialExtraStmts). An
    // explicit DEFAULT is 42601 ("multiple default values specified"),
    // like CREATE TABLE. The create runs after `t`'s last use below
    // (it needs `&mut eng`).
    if serial.is_some() && default.is_some() {
        return Err(exec_err(
            "42601",
            format!(
                "multiple default values specified for column \"{}\" of table \"{}\"",
                col, name
            ),
        ));
    }
    let default = default.clone();
    let serial_kind = serial.filter(|_| default.is_none());
    next.defaults.push(default);
    // v2.27: constraints arriving by ADD COLUMN propagation land
    // non-local on the child.
    let col_propagating = ADD_COLUMN_PROPAGATING.with(|c| c.get());
    next.checks.extend(checks.iter().map(|c| {
        let mut c = c.clone();
        if col_propagating {
            c.is_local = false;
        }
        c
    }));
    next.uniques.extend(uniques.iter().map(|u| {
        let mut u = u.clone();
        if col_propagating {
            u.is_local = false;
        }
        u
    }));
    if let Some(pk) = pkey {
        if next.pkey.is_some() {
            return Err(exec_err(
                "42P16",
                "multiple primary keys for table".to_string(),
            ));
        }
        let mut pk = pk.clone();
        if col_propagating {
            pk.is_local = false;
        }
        next.pkey = Some(pk);
    }
    // Validate FKs against the new table shape.
    let next_meta = TableMeta::of(&next);
    for fk in fks {
        // v2.54: shape-aware validation — a REFERENCES on the
        // column being added names the new column itself.
        validate_fk_def_next(eng, ctx, name, &next, fk)?;
    }
    next.fks.extend(fks.iter().map(|f| {
        let mut f = f.clone();
        if col_propagating {
            f.is_local = false;
        }
        f
    }));
    // Rewrite every row with the new column value (default or NULL).
    // Reuse the old row ids so existing indexes stay valid; the WAL
    // replays them as InsertRows. Copy the visible rows out first; the
    // borrow of `t` must end before eval_default.
    let old_cols = t.columns.len();
    let old_rows: Vec<(u64, Row, Vec<u32>)> = t
        .rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        .map(|r| (r.id, r.values.clone(), r.toast.clone()))
        .collect();
    // v0.65: create the serial backing sequence now that `t`'s borrow
    // has ended, and point the new column's default at it.
    if let Some(kind) = serial_kind {
        let seq_name = create_serial_sequence(eng, ctx, name, col, kind, None)?;
        *next
            .defaults
            .last_mut()
            .expect("new column default just pushed") = Some(DefaultExpr::Nextval(seq_name));
    }
    // v2.28: identity backing sequence (fresh, or the partitioned
    // parent's shared sequence when propagating). The row-fill loop
    // below evaluates the new column's default per existing row, so
    // a populated table is filled from the sequence in row order
    // (PG19 ATExecAddColumn for identity).
    if let Some((_, opts)) = &identity {
        let seq_name = match &identity_seq {
            Some(sn) => sn.clone(),
            None => create_identity_sequence(eng, ctx, name, col, *col_type, opts, None)?,
        };
        *next
            .defaults
            .last_mut()
            .expect("new column default just pushed") = Some(DefaultExpr::Nextval(seq_name));
    }
    // v0.42: a rewrite must mint fresh row ids. Reusing the old ids
    // violates the "globally unique, never reused" invariant: the old
    // table version still holds rows with those ids, so UPDATE/DELETE
    // misread the new version as a concurrent update (40001). PG's own
    // rewrite is a DELETE+INSERT with new ctids; this is the same shape.
    let new_ids: Vec<u64> = (0..old_rows.len()).map(|_| eng.alloc_row_id()).collect();
    let mut new_rows = Vec::with_capacity(old_rows.len());
    for ((old_id, values, old_toast), new_id) in old_rows.into_iter().zip(new_ids) {
        // v0.65: the new column's default is the one just pushed.
        let dv = match next.defaults.last() {
            Some(Some(d)) => eval_default(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                d,
                col_type,
                col,
            )?,
            _ => Value::Null,
        };
        let mut nv = Vec::with_capacity(old_cols + 1);
        nv.extend_from_slice(&values);
        // Defensive: tolerate rows narrower than the old schema (shouldn't happen).
        while nv.len() < old_cols {
            nv.push(Value::Null);
        }
        nv.push(dv);
        // v2.47: a generated column's fill is its generation
        // expression over the row's other columns (both STORED and
        // VIRTUAL — this engine materializes both on write).
        if generated.is_some() {
            compute_generated_columns(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                &next_meta,
                &mut nv,
            )?;
        }
        // New CHECK constraints must hold for existing rows.
        check_row_constraints(
            eng,
            ctx.snap,
            ctx.own,
            ctx.session,
            ctx.role,
            &next_meta,
            name,
            &nv,
        )?;
        new_rows.push({
            let mut rv = RowVersion::plain(new_id, Row::new(nv), ctx.write_xid);
            // v0.41: ADD COLUMN must not orphan TOAST metadata — carry
            // the per-cell value ids forward (PG keeps the toast
            // pointers across a rewrite); the new column's flag is 0.
            let mut flags = old_toast;
            flags.resize(old_cols, 0);
            flags.push(0);
            rv.toast = flags;
            // v0.42: the row id changed, so migrate surviving index
            // entries to the new id. The indexed key columns are
            // untouched (the new column is appended), so the keys are
            // identical; only the row id moves. v0.77: temp tables
            // have no global indexes — skip (index_insert_row below
            // already no-ops for temp tables via its session guard).
            if !is_temp {
                eng.db.index_remove_row(name, old_id, &values);
            }
            eng.db
                .index_insert_row(name, new_id, &rv.values, ctx.session);
            rv
        });
    }
    // Backing indexes for new unique/pkey constraints.
    let mut new_indexes: Vec<(String, Vec<String>, bool, Vec<String>)> = Vec::new();
    for u in uniques {
        new_indexes.push((
            u.name.clone(),
            u.cols.clone(),
            u.nulls_not_distinct,
            u.include.clone(),
        ));
    }
    if let Some(pk) = pkey {
        new_indexes.push((pk.name.clone(), pk.cols.clone(), false, pk.include.clone()));
    }
    // v0.37: adding the first toastable column earns the table a toast
    // table (like PG), so reltoastrelid is set even before any row is
    // toasted. The toast table's CREATE is its own write op, so
    // ROLLBACK removes it while alter_swap's AlterTable op restores the
    // old version (whose toast_relid is still 0).
    ensure_toast_table_eager(eng, ctx, name, &mut next);
    // v2.69 (cluster B4): PG19 — a VOLATILE column default forces a
    // table rewrite in ATExecAddColumn, and a rewrite drops the toast
    // table when no column needs one (every attstorage PLAIN). The
    // test_storage sequence: SET STORAGE PLAIN on the last toastable
    // column, then ADD COLUMN ... DEFAULT random() — PG's rewrite
    // leaves reltoastrelid = 0. (A constant default is a fast
    // default in PG: no rewrite, toast survives.) Runs after the
    // eager ensure above, whose type-based check would otherwise
    // immediately re-create the toast table for PLAIN text columns.
    if next.toast_relid != 0
        && next
            .col_storage
            .iter()
            .all(|s| *s == crate::storage::toast_storage::PLAIN)
        && matches!(next.defaults.last(), Some(Some(crate::sql::DefaultExpr::Expr(e))) if expr_is_volatile(&eng.db, e))
    {
        next.toast_relid = 0;
    }
    alter_swap(eng, ctx, name, None, next, Some(new_rows))?;
    for (ix_name, cols, nnd, inc) in new_indexes {
        if eng.db.is_temp_table(ctx.session, name) {
            // v0.77: temp tables have no backing global indexes (v0.22);
            // duplicates are checked by scanning the rows.
            temp_unique_dup_check(eng, ctx, name, &ix_name, &cols, nnd)?;
        } else {
            create_constraint_index(eng, ctx, name, &ix_name, &cols, true, nnd, &inc, false)?;
        }
    }
    Ok(ExecResult::Command {
        tag: format!("ALTER TABLE"),
    })
}

pub(crate) fn alter_drop_column(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    cascade: bool,
) -> Result<ExecResult, ExecError> {
    alter_drop_column_ext(eng, ctx, name, col, cascade, false, false)
}

/// v1.97: partition-child propagation entry for DROP COLUMN: the
/// drop was already authorized at the partitioned parent, so the
/// inherited-column guard (PG's `recursing` case) is bypassed.
/// v1.97: DROP COLUMN propagation into a partition subtree (see
/// alter_drop_column_propagate).
fn drop_column_partition_tree(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    cascade: bool,
) -> Result<(), ExecError> {
    alter_drop_column_propagate(eng, ctx, name, col, cascade)?;
    let children: Vec<String> = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .and_then(|t| t.partition.as_ref())
        .map(|p| p.children.clone())
        .unwrap_or_default();
    for child in &children {
        if eng.db.is_temp_table(ctx.session, child) {
            continue;
        }
        drop_column_partition_tree(eng, ctx, child, col, cascade)?;
    }
    Ok(())
}

pub(crate) fn alter_drop_column_propagate(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    cascade: bool,
) -> Result<ExecResult, ExecError> {
    alter_drop_column_ext(eng, ctx, name, col, cascade, false, true)
}

/// v2.54: PG19 ATExecDropColumn recursion for plain inheritance —
/// dropping a column from a parent drops it from every descendant
/// that holds it only by inheritance through this parent. A child
/// with a local (merged) definition keeps the column (it becomes
/// purely local, inhcount dropping to 0 by derivation); a child
/// inheriting it from another parent as well keeps it too.
/// Recursion continues only into children the column was actually
/// dropped from (a kept column still passes it to grandchildren).
pub(crate) fn drop_column_inheritance_tree(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    parent: &str,
    col: &str,
    cascade: bool,
) -> Result<(), ExecError> {
    for child in direct_inheritance_children(eng, ctx, parent) {
        let Some(ct) = eng
            .db
            .find_table(&child, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned()
        else {
            continue;
        };
        let Some(ci) = ct.column_index(col) else {
            continue;
        };
        let inh = crate::exec::locality::att_inhcount(
            &eng.db,
            ctx.snap,
            &ctx.all_xids,
            ctx.session,
            &ct,
            col,
        );
        if ct.att_is_local(ci) || inh > 1 {
            continue;
        }
        alter_drop_column_ext(eng, ctx, &child, col, cascade, false, true)?;
        drop_column_inheritance_tree(eng, ctx, &child, col, cascade)?;
    }
    Ok(())
}

/// v1.97: `bypass_typed` serves ALTER TYPE ... CASCADE propagation.
pub(crate) fn alter_drop_column_ext(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    cascade: bool,
    bypass_typed: bool,
    bypass_inherited: bool,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?;
    // v1.96 finishing pass: PG19 forbids this on typed tables
    // (the column set is owned by the OF type).
    if !bypass_typed && eng.db.typed_tables.contains_key(name) {
        return Err(exec_err(
            "42P16",
            "cannot drop column from typed table".to_string(),
        ));
    }
    // v1.97: PG19 ATExecDropColumn — an inherited column cannot be
    // dropped in the child (attinhcount > 0, not recursing).
    if !bypass_inherited && ancestor_has_column(eng, ctx, t, col) {
        return Err(exec_err(
            "42P16",
            format!("cannot drop inherited column \"{}\"", col),
        ));
    }
    let ci = t.column_index(col).ok_or_else(|| {
        exec_err(
            "42703",
            format!("column \"{}\" of relation \"{}\" does not exist", col, name),
        )
    })?;
    // v1.80: a partitioned table's key column cannot be dropped (PG19
    // ATExecDropColumn), whether the key names it directly or through an
    // expression. v1.79 accepted it and left the key pointing at a column
    // that no longer existed.
    if let Some(p) = t.partition.as_ref().filter(|p| p.is_partitioned) {
        let in_key = p.key.iter().any(|k| match &k.expr {
            None => k.col == ci,
            Some(e) => {
                let mut refs = Vec::new();
                collect_col_refs(e, &mut refs);
                refs.iter().any(|(_, r)| r == col)
            }
        });
        if in_key {
            return Err(exec_err(
                "42P16",
                format!(
                    "cannot drop column \"{}\" because it is part of the partition key of relation \"{}\"",
                    col, name
                ),
            ));
        }
    }
    // v0.77: temp tables have no global indexes, no views can depend on
    // them, and no other catalog table's FKs reference them — a
    // same-named permanent table's catalog objects must not be touched
    // when the temp table shadows it.
    let is_temp = eng.db.is_temp_table(ctx.session, name);
    // Dependency scan.
    let mut dep_constraints: Vec<String> = Vec::new();
    for c in &t.checks {
        let mut refs = Vec::new();
        collect_col_refs(&c.expr, &mut refs);
        if refs.iter().any(|(_, r)| r == col) {
            dep_constraints.push(format!("constraint \"{}\"", c.name));
        }
    }
    for u in &t.uniques {
        if u.cols.iter().any(|c| c == col) || u.include.iter().any(|c| c == col) {
            dep_constraints.push(format!("constraint \"{}\"", u.name));
        }
    }
    if let Some(pk) = &t.pkey {
        if pk.cols.iter().any(|c| c == col) || pk.include.iter().any(|c| c == col) {
            dep_constraints.push(format!("constraint \"{}\"", pk.name));
        }
    }
    // v2.44: EXCLUDE constraints referencing the column (element
    // expression refs or INCLUDE) are dependents too.
    for x in &t.excls {
        let mut refs = Vec::new();
        for e in &x.elems {
            collect_col_refs(&e.expr, &mut refs);
        }
        if let Some(pred) = &x.predicate {
            collect_col_refs(pred, &mut refs);
        }
        if refs.iter().any(|(_, r)| r == col) || x.include.iter().any(|c| c == col) {
            dep_constraints.push(format!("constraint \"{}\"", x.name));
        }
    }
    for fk in &t.fks {
        if fk.cols.iter().any(|c| c == col) {
            dep_constraints.push(format!("constraint \"{}\"", fk.name));
        }
    }
    // Other tables' FKs referencing this column.
    let mut dep_fks: Vec<(String, String)> = Vec::new();
    if !is_temp {
        for (tname, vs) in &eng.db.tables {
            if tname == name {
                continue;
            }
            let Some(ot) = vs
                .iter()
                .find(|t| crate::storage::table_visible(t, ctx.snap, &ctx.all_xids))
            else {
                continue;
            };
            for fk in &ot.fks {
                if fk.ref_table != name {
                    continue;
                }
                // Empty ref_cols = references our pkey.
                let ref_cols: Vec<String> = if fk.ref_cols.is_empty() {
                    t.pkey.as_ref().map(|p| p.cols.clone()).unwrap_or_default()
                } else {
                    fk.ref_cols.clone()
                };
                // v2.31: a PERIOD foreign key also depends on the
                // referenced PERIOD column, which is not part of
                // ref_cols.
                if ref_cols.iter().any(|c| c == col) || fk.ref_period_col.as_deref() == Some(col) {
                    dep_fks.push((tname.clone(), fk.name.clone()));
                }
            }
        }
    }
    // Indexes on the column.
    let mut dep_indexes: Vec<String> = Vec::new();
    if !is_temp {
        for (ix_name, ix) in &eng.db.indexes {
            if ix.def.table != name {
                continue;
            }
            // v2.05: skip already-dropped index versions — the map
            // retains them for MVCC, and a same-named index dropped
            // with an earlier incarnation of this table otherwise
            // gets "dropped" again here and fails 42P01 in
            // drop_index_internal (indexing.sql idxpart_col1_idx).
            if !crate::storage::index_visible(&ix.def, ctx.snap, &ctx.all_xids) {
                continue;
            }
            if ix.def.col_names.iter().any(|c| c == col)
                || ix.def.include_names.iter().any(|c| c == col)
            {
                dep_indexes.push(ix_name.clone());
            }
        }
    }
    // Views reading the table. v2.61: PG19's view dependencies
    // are per-column — only views that actually reference THIS
    // column block (or cascade-drop with) the DROP COLUMN.
    let mut dep_views: Vec<String> = Vec::new();
    if !is_temp {
        for (vname, vs) in &eng.db.views {
            if vs.iter().any(|v| {
                crate::storage::view_visible(v, ctx.snap, ctx.own)
                    && v.deps.iter().any(|d| d == name)
                    && crate::exec::viewdml::view_depends_on_column(
                        eng,
                        ctx.snap,
                        ctx.own,
                        ctx.session,
                        vname,
                        v,
                        name,
                        col,
                    )
            }) {
                dep_views.push(vname.clone());
            }
        }
    }
    // v2.05: capture the RI index name now — `t`'s borrow must end
    // before the CASCADE mutations below.
    let ri_index_name: Option<String> = match &t.replica_identity {
        crate::storage::ReplicaIdentity::Index(n) => Some(n.clone()),
        _ => None,
    };
    // v2.05: generated columns whose generation expression references
    // the dropped column are NORMAL dependents (PG19 generated_*.out
    // gtest10: 2BP01). The dropped column's own generation expression
    // is not a dependent.
    let mut dep_gen: Vec<String> = Vec::new();
    for (i, g) in t.gen_cols.iter().enumerate() {
        if i == ci {
            continue;
        }
        if let Some((expr, _stored)) = g {
            let mut refs = Vec::new();
            collect_col_refs(expr, &mut refs);
            if refs.iter().any(|(_, r)| r == col) {
                dep_gen.push(t.columns[i].0.clone());
            }
        }
    }
    // v2.05: publications whose column list or row filter for this
    // table references the column are NORMAL dependents (PG19
    // publication.out testpub_tbl5: 2BP01 with DETAIL naming the
    // publication). (pub_name, in_column_list, in_row_filter)
    let tbl_key = crate::exec::publication::base_name(name).to_lowercase();
    let mut dep_pubs: Vec<(String, bool, bool)> = Vec::new();
    if !is_temp {
        for (pname, p) in &eng.db.publications {
            if let Some(spec) = p.table_specs.get(&tbl_key) {
                let in_cols = spec
                    .cols
                    .as_ref()
                    .is_some_and(|cs| cs.iter().any(|c| c.eq_ignore_ascii_case(col)));
                let in_filter = spec.filter.as_ref().is_some_and(|f| {
                    let mut refs = Vec::new();
                    collect_col_refs(f, &mut refs);
                    refs.iter().any(|(_, r)| r.eq_ignore_ascii_case(col))
                });
                if in_cols || in_filter {
                    dep_pubs.push((pname.clone(), in_cols, in_filter));
                }
            }
        }
    }
    // v2.05: PG19 dependency classes — this table's own CHECK /
    // UNIQUE / PK constraints and plain indexes on the column are
    // AUTO/INTERNAL dependents: they are dropped WITH the column
    // even under RESTRICT (alter_table.out atacc1 value / old_system
    // _table othercol), so dep_constraints / dep_indexes no longer
    // block; the unconditional drop code below removes them either
    // way. Only NORMAL dependents block: other tables' FKs, views,
    // generated expressions, publications.
    if !cascade
        && (!dep_fks.is_empty()
            || !dep_views.is_empty()
            || !dep_gen.is_empty()
            || !dep_pubs.is_empty())
    {
        if let Some((pname, _, _)) = dep_pubs.first() {
            let mut e = exec_err(
                "2BP01",
                format!(
                    "cannot drop column {} of table {} because other objects depend on it",
                    col,
                    crate::exec::publication::base_name(name)
                ),
            );
            e.detail = Some(format!(
                "publication of table {} in publication {} depends on column {} of table {}",
                crate::exec::publication::base_name(name),
                pname,
                col,
                crate::exec::publication::base_name(name)
            ));
            return Err(e);
        }
        let first = dep_fks
            .first()
            .map(|(_, f)| f.as_str())
            .or(dep_views.first().map(|s| s.as_str()))
            .or(dep_gen.first().map(|s| s.as_str()))
            .unwrap_or("?");
        return Err(exec_err(
            "2BP01",
            format!(
                "cannot drop column {} of table {} because {} depends on it",
                col, name, first
            ),
        ));
    }
    // Snapshot the table state and end `t`'s borrow before CASCADE
    // mutations (they need `eng` mutably).
    let mut next = t.clone();
    let old_rows: Vec<(u64, Row, Vec<u32>)> = t
        .rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        .map(|r| (r.id, r.values.clone(), r.toast.clone()))
        .collect();
    let _ = t;
    // CASCADE: drop dependent objects.
    // v0.98: sequences OWNED BY this column are dropped with it (PG19:
    // the OWNED BY link is an AUTO dependency — the sequence goes away
    // with the column, with or without CASCADE).
    let own_sess = if is_temp { Some(ctx.session) } else { None };
    let owned_here: Vec<String> = eng
        .db
        .sequences
        .iter()
        .filter_map(|(sname, vs)| {
            vs.iter()
                .find(|s| crate::storage::seq_visible(s, ctx.snap, ctx.own))
                .filter(|s| {
                    s.owned_by
                        .as_ref()
                        .is_some_and(|(t, c, ss)| t == name && c == col && *ss == own_sess)
                })
                .map(|_| sname.clone())
        })
        .collect();
    for sname in &owned_here {
        drop_serial_sequence(eng, ctx, sname)?;
    }
    // v2.05 CASCADE: publication dependents — strip the column from
    // the publication's column list; a row filter referencing the
    // column (or a list that becomes empty) removes the table entry
    // from the publication entirely (the pg_publication_rel row is
    // the dependent object). Under RESTRICT we already returned.
    if cascade {
        for (pname, _in_cols, in_filter) in &dep_pubs {
            let prev = eng.db.publications.get(pname).cloned();
            if let Some(p) = eng.db.publications.get_mut(pname) {
                if *in_filter {
                    p.tables.retain(|tn| {
                        crate::exec::publication::base_name(tn).to_lowercase() != tbl_key
                    });
                    p.table_specs.remove(&tbl_key);
                } else if let Some(spec) = p.table_specs.get_mut(&tbl_key) {
                    if let Some(cs) = spec.cols.as_mut() {
                        cs.retain(|c| !c.eq_ignore_ascii_case(col));
                        if cs.is_empty() {
                            // handled below via removal flag
                        }
                    }
                }
                let emptied = p
                    .table_specs
                    .get(&tbl_key)
                    .is_some_and(|s| s.cols.as_ref().is_some_and(|cs| cs.is_empty()));
                if emptied {
                    p.tables.retain(|tn| {
                        crate::exec::publication::base_name(tn).to_lowercase() != tbl_key
                    });
                    p.table_specs.remove(&tbl_key);
                }
            }
            ctx.writes.push(crate::storage::WriteOp::AlterPublication {
                name: pname.clone(),
                prev,
            });
        }
        // CASCADE: dependent generated columns lose their generation
        // expression (they keep their stored values and become plain
        // columns; PG drops the dependent — named divergence).
        for gname in &dep_gen {
            if let Some(pos) = next.columns.iter().position(|(n, _)| n == gname) {
                if let Some(slot) = next.gen_cols.get_mut(pos) {
                    *slot = None;
                }
            }
        }
    }
    // v2.05: when the column's AUTO drop removes the replica
    // identity index, the table's replica identity reverts to
    // DEFAULT (PG19: dropping the RI index resets relreplident).
    if let Some(ixname) = &ri_index_name {
        if dep_indexes.iter().any(|n| n == ixname) {
            next.replica_identity = crate::storage::ReplicaIdentity::Default;
        }
    }
    // Views first (they only read).
    for v in &dep_views {
        drop_view_internal(eng, ctx, v)?;
    }
    // This table's dependent constraints and their backing indexes.
    let drop_idx_for: Vec<String> = next
        .uniques
        .iter()
        .filter(|u| u.cols.iter().any(|c| c == col) || u.include.iter().any(|c| c == col))
        .map(|u| u.name.clone())
        .chain(
            next.pkey
                .iter()
                .filter(|p| p.cols.iter().any(|c| c == col) || p.include.iter().any(|c| c == col))
                .map(|p| p.name.clone()),
        )
        .collect();
    next.checks.retain(|c| {
        let mut refs = Vec::new();
        collect_col_refs(&c.expr, &mut refs);
        !refs.iter().any(|(_, r)| r == col)
    });
    next.uniques
        .retain(|u| !u.cols.iter().any(|c| c == col) && !u.include.iter().any(|c| c == col));
    if next
        .pkey
        .as_ref()
        .is_some_and(|p| p.cols.iter().any(|c| c == col) || p.include.iter().any(|c| c == col))
    {
        next.pkey = None;
    }
    // v2.44: EXCLUDE defs referencing the column die with it
    // (their backing indexes are in dep_indexes via col/include
    // names; expression-element indexes are dropped by name here).
    let dropped_excls: Vec<String> = next
        .excls
        .iter()
        .filter(|x| {
            let mut refs = Vec::new();
            for e in &x.elems {
                collect_col_refs(&e.expr, &mut refs);
            }
            if let Some(pred) = &x.predicate {
                collect_col_refs(pred, &mut refs);
            }
            refs.iter().any(|(_, r)| r == col) || x.include.iter().any(|c| c == col)
        })
        .map(|x| x.name.clone())
        .collect();
    if !dropped_excls.is_empty() {
        next.excls.retain(|x| !dropped_excls.contains(&x.name));
    }
    next.fks.retain(|fk| !fk.cols.iter().any(|c| c == col));
    // v0.77: temp tables have no backing global indexes — never touch
    // the global index map for them.
    if !is_temp {
        for ix in drop_idx_for {
            // v0.9: DROP the backing index for the dropped UNIQUE/PK constraint.
            // Use direct map removal (bypasses MVCC visibility which may miss
            // the index due to snapshot timing). v2.26: the WAL
            // converter (records_for_commit) now treats a DropIndex
            // op whose entry is absent from the map as ours to log —
            // previously the absent entry failed its ownership check
            // and the drop never reached the WAL, so crash recovery
            // resurrected the index (see the DropIndex arm there).
            // v2.55: the map key is schema-qualified for indexes on
            // schema-qualified tables; the write op names the key.
            let key = eng.db.index_storage_key(name, &ix);
            if let Some(index) = eng.db.indexes.remove(&key) {
                ctx.writes.push(WriteOp::DropIndex {
                    name: key.clone(),
                    index,
                });
            }
        }
    }
    // Other tables' FKs referencing the column.
    for (tname, fk_name) in &dep_fks {
        alter_drop_constraint_internal(eng, ctx, tname, fk_name)?;
    }
    // Indexes on the column (non-constraint ones; constraint ones already dropped).
    for ix in &dep_indexes {
        if eng.db.indexes.contains_key(ix) {
            drop_index_internal(eng, ctx, ix)?;
        }
    }
    // v2.44: backing indexes of dropped EXCLUDE defs whose element
    // was an expression (not visible to the col_names scan above).
    if !is_temp {
        for xn in &dropped_excls {
            // v2.55: resolve the (possibly schema-qualified) key.
            let key = eng.db.index_storage_key(name, xn);
            if eng.db.indexes.contains_key(&key) {
                drop_index_internal(eng, ctx, &key)?;
            }
        }
    }
    // Remaining indexes: shift positions after the dropped column.
    // v0.77: temp tables have no global indexes, so there is nothing
    // to shift.
    let mut index_defs: Vec<(String, Vec<usize>, Vec<String>)> = Vec::new();
    if !is_temp {
        for (ix_name, ix) in &eng.db.indexes {
            if ix.def.table != name {
                continue;
            }
            // v2.05: indexes already dropped above as dependents of
            // the column (marked dropped_xmax by this statement)
            // must not enter the shift/re-create pass — re-dropping
            // them failed 42P01 (a latent bug the old RESTRICT block
            // masked: it errored before reaching this code).
            if !crate::storage::index_visible(&ix.def, ctx.snap, &ctx.all_xids) {
                continue;
            }
            index_defs.push((
                ix_name.clone(),
                ix.def.cols.clone(),
                ix.def.col_names.clone(),
            ));
        }
    }
    // Now mutate the table shape.
    next.columns.remove(ci);
    // v1.41: remove the dropped column's attnum slot too — but do NOT
    // decrement next_attnum (PG never reuses dropped attnums).
    next.attnums.remove(ci);
    next.not_null.remove(ci);
    next.defaults.remove(ci);
    // v1.93: keep the declared bit typmods parallel too.
    if next.bit_typmods.len() > ci {
        next.bit_typmods.remove(ci);
    }
    // v0.37: keep the per-column TOAST storage parallel to `columns`.
    next.col_storage.remove(ci);
    // v2.30: keep the per-column statistics targets parallel too.
    if next.col_stattarget.len() > ci {
        next.col_stattarget.remove(ci);
    }
    // v2.03: keep generated-column metadata parallel too — leaving
    // it long made later writes index columns[] out of bounds (the
    // testpub_tbl5 crash in the v2.03 schedule run).
    if next.gen_cols.len() > ci {
        next.gen_cols.remove(ci);
    }
    // v0.41: keep the per-column COMPRESSION metadata parallel too.
    if next.col_compression.len() > ci {
        next.col_compression.remove(ci);
    }
    // v2.16: keep the composite/domain type slots parallel too —
    // leaving them long misaligned every later column, which
    // alter_inherit's type comparison reads as a type mismatch
    // (the atacc3 drop/re-add column INHERIT failure).
    if next.composite_types.len() > ci {
        next.composite_types.remove(ci);
    }
    if next.domain_types.len() > ci {
        next.domain_types.remove(ci);
    }
    if next.domain_elem.len() > ci {
        next.domain_elem.remove(ci);
    }
    // v1.80: shift partition key positions like the index positions.
    // A partitioned table's own key is in its own column space. A leaf's
    // key is a copy of its parent's (parent column space, never consulted
    // for routing): DROP COLUMN propagation alters the parent first, so
    // re-copy the parent's now-shifted key. v1.79 shifted neither, and
    // the next routed INSERT or PARTITION OF read past the row.
    if let Some(p) = next.partition.as_mut() {
        if p.is_partitioned {
            for k in &mut p.key {
                if k.expr.is_none() && k.col > ci {
                    k.col -= 1;
                }
            }
        } else if let Some(parent_key) = p.parent.as_ref().and_then(|pn| {
            eng.db
                .find_table(pn, ctx.snap, &ctx.all_xids, ctx.session)
                .and_then(|pt| pt.partition.as_ref())
                .map(|pp| pp.key.clone())
        }) {
            p.key = parent_key;
        }
    }
    // CHECK expressions reference columns by name; nothing to shift.
    // Rewrite rows without the column. v0.42: mint fresh row ids (see
    // ADD COLUMN above) — the surviving indexes are dropped and
    // re-created from the rewritten rows below, so they pick the new
    // ids up automatically.
    let new_ids: Vec<u64> = (0..old_rows.len()).map(|_| eng.alloc_row_id()).collect();
    let mut new_rows = Vec::with_capacity(old_rows.len());
    for ((_, values, old_toast), new_id) in old_rows.into_iter().zip(new_ids) {
        let mut values = values.to_vec();
        let mut flags = old_toast;
        if values.len() > ci {
            values.remove(ci);
            // v0.41: DROP COLUMN keeps the surviving cells' TOAST value
            // ids (only the dropped column's flag goes away with it).
            if flags.len() > ci {
                flags.remove(ci);
            }
        }
        let mut rv = RowVersion::plain(new_id, Row::new(values), ctx.write_xid);
        flags.resize(rv.toast.len(), 0);
        rv.toast = flags;
        new_rows.push(rv);
    }
    // Shift index positions: drop each surviving index, rewrite the rows,
    // then re-create the index with positions adjusted, so undo (the
    // DropIndex+CreateIndex pair) and WAL (new def logged) stay correct.
    // v1.80: the drops must be logged BEFORE the row rewrite. The WAL
    // batch then reads DropIndex -> AlterTable/InsertRows -> CreateIndex,
    // and replay never indexes the rewritten, shorter rows through a stale
    // definition. v1.79 dropped after the rewrite; recovery panicked in
    // index_insert_row and the data directory never reopened.
    struct ShiftedIndex {
        name: String,
        cols: Vec<usize>,
        col_names: Vec<String>,
        unique: bool,
        internal: bool,
        // v2.08: NULLS NOT DISTINCT survives the rebuild.
        nulls_not_distinct: bool,
        // v2.29: parent link + INCLUDEs survive the rebuild.
        parent_index: Option<String>,
        include_names: Vec<String>,
        include_cols: Vec<usize>,
        desc: Vec<bool>,
        nulls_first: Vec<bool>,
        exprs: Vec<Option<String>>,
        collates: Vec<Option<String>>,
        opclasses: Vec<Option<String>>,
        predicate: Option<String>,
        planner_usable: bool,
    }
    let mut shifted: Vec<ShiftedIndex> = Vec::with_capacity(index_defs.len());
    for (ix_name, cols, col_names) in index_defs {
        let snapshot = eng.db.indexes.get(&ix_name).cloned().expect("found above");
        drop_index_internal(eng, ctx, &ix_name)?;
        shifted.push(ShiftedIndex {
            name: ix_name,
            cols,
            col_names,
            unique: snapshot.def.unique,
            internal: snapshot.def.internal,
            nulls_not_distinct: snapshot.def.nulls_not_distinct,
            parent_index: snapshot.def.parent_index.clone(),
            include_names: snapshot.def.include_names.clone(),
            include_cols: snapshot.def.include_cols.clone(),
            desc: snapshot.def.desc.clone(),
            nulls_first: snapshot.def.nulls_first.clone(),
            exprs: snapshot.def.exprs.clone(),
            collates: snapshot.def.collates.clone(),
            opclasses: snapshot.def.opclasses.clone(),
            predicate: snapshot.def.predicate.clone(),
            planner_usable: snapshot.def.planner_usable,
        });
    }
    alter_swap(eng, ctx, name, None, next, Some(new_rows))?;
    // v2.30: extended-statistics dependency cleanup (PG19: a
    // statistics object that references the dropped column — as a
    // plain item or inside an expression — is an AUTO dependent and
    // is dropped whole; survivors' plain items above the dropped
    // position shift down one, and their built payloads are
    // invalidated because the stored attnums moved).
    {
        let dropped_att = (ci + 1) as u16;
        let tbl_base = crate::exec::extstats::stats_base_name(name);
        eng.db.ext_stats.retain(|o| {
            if crate::exec::extstats::stats_base_name(&o.table) != tbl_base {
                return true;
            }
            !o.items.iter().any(|it| match it {
                crate::storage::ExtStatItem::Column(a) => *a == dropped_att,
                crate::storage::ExtStatItem::Expr(_, e) => {
                    let mut refs = Vec::new();
                    collect_col_refs(e, &mut refs);
                    refs.iter().any(|(_, r)| r.eq_ignore_ascii_case(col))
                }
            })
        });
        for o in eng.db.ext_stats.iter_mut() {
            if crate::exec::extstats::stats_base_name(&o.table) != tbl_base {
                continue;
            }
            let mut shifted = false;
            for it in o.items.iter_mut() {
                if let crate::storage::ExtStatItem::Column(a) = it {
                    if *a > dropped_att {
                        *a -= 1;
                        shifted = true;
                    }
                }
            }
            if shifted {
                o.data = crate::storage::ExtStatData::default();
                o.data_inh = None;
            }
        }
    }
    for ShiftedIndex {
        name: ix_name,
        cols,
        col_names,
        unique,
        internal,
        nulls_not_distinct,
        parent_index,
        include_names,
        include_cols,
        desc,
        nulls_first,
        exprs,
        collates,
        opclasses,
        predicate,
        planner_usable,
    } in shifted
    {
        let new_cols: Vec<usize> = cols
            .into_iter()
            .map(|p| if p > ci { p - 1 } else { p })
            .collect();
        let new_include_cols: Vec<usize> = include_cols
            .into_iter()
            .map(|p| if p > ci { p - 1 } else { p })
            .collect();
        let mut def = IndexDef::plain(
            ix_name.clone(),
            name.to_string(),
            new_cols,
            col_names,
            unique,
            internal,
            ctx.own,
        );
        def.nulls_not_distinct = nulls_not_distinct;
        def.parent_index = parent_index;
        def.include_names = include_names;
        def.include_cols = new_include_cols;
        def.desc = desc;
        def.nulls_first = nulls_first;
        def.exprs = exprs;
        def.collates = collates;
        def.opclasses = opclasses;
        def.predicate = predicate;
        def.planner_usable = planner_usable;
        let mut ix = Index::new(def);
        let t2 = eng
            .db
            .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("just altered");
        for r in &t2.rows {
            let key = ix.key_for(&r.values);
            ix.insert(key, r.id);
        }
        eng.db.indexes.insert(ix_name.clone(), ix);
        ctx.writes.push(WriteOp::CreateIndex { name: ix_name });
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// Drop an index by name, logging WriteOp::DropIndex. Used by ALTER TABLE
/// CASCADE paths.
pub(crate) fn drop_index_internal(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
) -> Result<(), ExecError> {
    let snapshot = eng
        .db
        .find_index(name, ctx.snap, &ctx.all_xids)
        .ok_or_else(|| exec_err("42P01", format!("index \"{}\" does not exist", name)))?
        .clone();
    eng.db
        .find_index_mut(name, ctx.snap, &ctx.all_xids)
        .expect("index still present")
        .def
        .dropped_xmax = ctx.own;
    // v2.55: the write op names the storage key, whichever form
    // the caller passed (bare name or key).
    let key = eng
        .db
        .index_storage_key(&snapshot.def.table, &snapshot.def.name);
    ctx.writes.push(WriteOp::DropIndex {
        name: key,
        index: snapshot,
    });
    Ok(())
}
/// True if a table already has a constraint with this name.
pub(crate) fn table_has_constraint(t: &Table, con: &str) -> bool {
    t.checks.iter().any(|c| c.name == con)
        || t.uniques.iter().any(|u| u.name == con)
        || t.pkey.as_ref().is_some_and(|p| p.name == con)
        || t.fks.iter().any(|f| f.name == con)
        || t.excls.iter().any(|x| x.name == con)
}

/// v0.77: duplicate check for ADD CONSTRAINT UNIQUE/PRIMARY KEY (or ADD
/// COLUMN with an inline unique/pkey constraint) on a temp table, which
/// has no backing global index (v0.22). Scans visible rows instead;
/// NULL keys are distinct, mirroring `create_constraint_index`.
pub(crate) fn temp_unique_dup_check(
    eng: &Engine,
    ctx: &StmtCtx,
    table: &str,
    cname: &str,
    cols: &[String],
    // v2.08: NULLS NOT DISTINCT of the constraint being added.
    nulls_not_distinct: bool,
) -> Result<(), ExecError> {
    let t = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?;
    let positions: Vec<usize> = cols
        .iter()
        .map(|c| {
            t.column_index(c).ok_or_else(|| {
                exec_err(
                    "42703",
                    format!("column \"{}\" of relation \"{}\" does not exist", c, table),
                )
            })
        })
        .collect::<Result<_, _>>()?;
    let mut seen: Vec<IndexKey> = Vec::new();
    for r in t
        .rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
    {
        let key = temp_key(&positions, &r.values);
        // PG: NULLs are distinct in unique constraints, unless the
        // constraint is NULLS NOT DISTINCT (v2.08).
        if !nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
            continue;
        }
        if seen.contains(&key) {
            return Err(exec_err(
                "23505",
                format!(
                    "duplicate key value violates unique constraint \"{}\"",
                    cname
                ),
            ));
        }
        seen.push(key);
    }
    Ok(())
}

/// v2.44: ALTER TABLE ... ADD CONSTRAINT ... EXCLUDE (PG19
/// ATExecAddConstraint / ATAddConstraint with CONSTR_EXCLUSION):
/// exclusion constraints are never inherited, so there is no
/// child propagation; existing rows are validated with the
/// could-not-create 23P01, then the definition lands on the table
/// and its catalog-only backing index is created.
pub(crate) fn alter_add_exclusion(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    x: &ExclDef,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let mut def = x.clone();
    if def.name.is_empty() {
        let parts: Vec<String> = def
            .elems
            .iter()
            .map(|e| crate::sql::excl_elem_name_part(&e.expr))
            .collect();
        let base = format!("{}_{}_excl", name, parts.join("_"));
        let mut cand = base.clone();
        let mut k = 1;
        while table_has_constraint(&t, &cand)
            || eng.db.find_index(&cand, ctx.snap, &ctx.all_xids).is_some()
        {
            cand = format!("{}{}", base, k);
            k += 1;
        }
        def.name = cand;
    } else if table_has_constraint(&t, &def.name) {
        return Err(exec_err(
            "42710",
            format!(
                "constraint \"{}\" for relation \"{}\" already exists",
                def.name, name
            ),
        ));
    }
    crate::exec::partition::validate_excl_def(&t, name, &def)?;
    crate::exec::indexes::validate_exclusion_existing(eng, ctx, &t, name, &def)?;
    let mut next = t.clone();
    next.excls.push(def.clone());
    if eng.db.is_temp_table(ctx.session, name) {
        alter_swap_temp(eng, ctx, name, None, next, None)?;
    } else {
        alter_swap(eng, ctx, name, None, next, None)?;
    }
    crate::exec::partition::create_exclusion_index(eng, ctx, name, &def)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

pub(crate) fn alter_add_constraint(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    check: &Option<CheckDef>,
    unique: &Option<UniqueDef>,
    pkey: &Option<UniqueDef>,
    fk: &Option<FkDef>,
    notnull: &Option<crate::sql::NotNullDef>,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?;
    // v2.16: PG19 StoreRelCheck (heap.c) — a NO INHERIT constraint
    // cannot be added to a partitioned table (42P16).
    if let Some(c) = check {
        if c.no_inherit && t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
            return Err(exec_err(
                "42P16",
                format!(
                    "cannot add NO INHERIT constraint to partitioned table \"{}\"",
                    name
                ),
            ));
        }
    }
    // v2.56: PG19 generated-column constraint bans at ADD
    // CONSTRAINT time: UNIQUE / PRIMARY KEY / FOREIGN KEY over a
    // virtual generated column, and FK actions over any generated
    // column (the action check precedes the virtual ban).
    if let Some(u) = unique {
        check_unique_gen_columns(&t.columns, &t.gen_cols, u, false)?;
    }
    if let Some(pk) = pkey {
        check_unique_gen_columns(&t.columns, &t.gen_cols, pk, true)?;
    }
    if let Some(f) = fk {
        check_fk_gen_columns(&t.columns, &t.gen_cols, f)?;
    }
    // v1.97: PG19 verifyNotNullPKCompatible — a NOT VALID
    // not-null constraint on a primary-key column, on the table
    // or any of its partitions, blocks ADD PRIMARY KEY (55000).
    if let Some(pk) = pkey {
        let mut candidates = vec![name.to_string()];
        candidates.extend(partition_descendants(eng, ctx, name));
        for cand in &candidates {
            let Some(ct) = eng
                .db
                .find_table(cand, ctx.snap, &ctx.all_xids, ctx.session)
            else {
                continue;
            };
            for col in &pk.cols {
                for c in &ct.checks {
                    if c.kind == crate::sql::CheckKind::NotNull && (c.not_valid || c.no_inherit) {
                        let mut refs = Vec::new();
                        crate::sql::collect_col_refs(&c.expr, &mut refs);
                        if refs.iter().any(|(_, r)| r == col) {
                            return Err(exec_err(
                                "55000",
                                format!("cannot create primary key on column \"{}\"", col),
                            ));
                        }
                    }
                }
            }
        }
    }
    // v1.96 finishing pass: PG19 ChooseConstraintName for unnamed
    // constraints ({table}_{col}_key / _fkey / _check, suffixed
    // until free on this table). Previously unnamed constraints
    // were stored with an empty name, so a later explicitly-named
    // add could not collide the way PG requires (tt9_c_key).
    let mut check = check.clone();
    let mut unique = unique.clone();
    let mut pkey = pkey.clone();
    let mut fk = fk.clone();
    let mut notnull = notnull.clone();
    {
        let taken = |n: &str| table_has_constraint(t, n);
        if let Some(u) = unique.as_mut() {
            if u.name.is_empty() {
                // v2.27: PG19 names a multi-column UNIQUE with ALL
                // key columns ({table}_{c1}_{c2}_key), as CREATE does.
                let base = format!(
                    "{}_{}_key",
                    name.rsplit('.').next().unwrap_or(name),
                    u.cols.join("_")
                );
                let mut cand = base.clone();
                let mut k = 1;
                while taken(&cand) {
                    cand = format!("{}{}", base, k);
                    k += 1;
                }
                u.name = cand;
            }
        }
        if let Some(u) = pkey.as_mut() {
            if u.name.is_empty() {
                let base = format!("{}_pkey", name.rsplit('.').next().unwrap_or(name));
                let mut cand = base.clone();
                let mut k = 1;
                while taken(&cand) {
                    cand = format!("{}{}", base, k);
                    k += 1;
                }
                u.name = cand;
            }
        }
        if let Some(f) = fk.as_mut() {
            if f.name.is_empty() {
                // v2.05: PG19 FK naming (all columns, suffix on
                // "fkey", 63-byte truncation) — shared with CREATE.
                f.name = crate::sql::pg_fk_auto_name(name, &f.cols, taken);
            }
        }
        if let Some(n) = notnull.as_mut() {
            if n.name.is_empty() {
                // v2.43: PG19 names an unnamed NOT NULL constraint
                // <table>_<col>_not_null (StoreRelNotNull via
                // ChooseConstraintName); it previously stayed empty,
                // so pg_constraint showed a nameless 'n' row and a
                // later ALTER CONSTRAINT could not address it.
                let base = format!(
                    "{}_{}_not_null",
                    name.rsplit('.').next().unwrap_or(name),
                    n.col
                );
                let mut cand = base.clone();
                let mut k = 1;
                while taken(&cand) {
                    cand = format!("{}{}", base, k);
                    k += 1;
                }
                n.name = cand;
            }
        }
        if let Some(c) = check.as_mut() {
            if c.name.is_empty() {
                // PG19 names an unnamed CHECK <table>_<firstcol>_check
                // (the CREATE path's def_add_check already does).
                let mut refs: Vec<(Option<String>, String)> = Vec::new();
                crate::sql::collect_col_refs(&c.expr, &mut refs);
                let base = match refs.first() {
                    Some((_, col)) => format!("{}_{}_check", name, col),
                    None => format!("{}_check", name),
                };
                let mut cand = base.clone();
                let mut k = 1;
                while taken(&cand) {
                    cand = format!("{}{}", base, k);
                    k += 1;
                }
                c.name = cand;
            }
        }
    }
    // v2.55: PG19 — ADD PRIMARY KEY propagating to a partition that
    // already carries a PK over the same columns ADOPTS it as the
    // clone (fkpart7: pkpart1's own PK becomes pkpart's child PK)
    // instead of erroring.
    if ADD_CONSTRAINT_PROPAGATING.with(|c| c.get())
        && let (Some(new_pk), Some(old_pk)) = (&pkey, &t.pkey)
        && new_pk.cols == old_pk.cols
    {
        let mut next = t.clone();
        if let Some(pk) = next.pkey.as_mut() {
            pk.is_local = false;
        }
        alter_swap(eng, ctx, name, None, next, None)?;
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    // v1.96 finishing pass: PG19 — a table can have only one
    // primary key (also covers an inherited pkey on the child).
    if pkey.is_some() && t.pkey.is_some() {
        return Err(exec_err(
            "42P16",
            format!(
                "multiple primary keys for table \"{}\" are not allowed",
                name
            ),
        ));
    }
    // v2.43: PG19 — a NOT ENFORCED check starts life NOT VALID
    // (convalidated=false) until an ENFORCED flip validates it.
    if let Some(c) = check.as_mut() {
        if !c.enforced {
            c.not_valid = true;
        }
    }
    // v2.27: a propagated ADD (parent -> child) lands non-local.
    let propagating = ADD_CONSTRAINT_PROPAGATING.with(|c| c.get());
    if propagating {
        if let Some(c) = check.as_mut() {
            c.is_local = false;
        }
        if let Some(u) = unique.as_mut() {
            u.is_local = false;
        }
        if let Some(u) = pkey.as_mut() {
            u.is_local = false;
        }
        if let Some(f) = fk.as_mut() {
            f.is_local = false;
        }
    }
    let check = &check;
    let unique = &unique;
    let pkey = &pkey;
    let fk = &fk;
    let notnull = &notnull;
    // v1.96 finishing pass: PG19 constraint names are unique per
    // relation across all kinds (tablecmds.c ConstraintNameExists):
    // adding a CHECK/UNIQUE/PK/FK whose name the table already
    // carries is an error — except an identical re-add of an
    // inherited definition, which merges. (The earlier global-scan
    // version false-fired on other tables' and dropped versions'
    // constraints.)
    {
        let cname = check
            .as_ref()
            .map(|c| c.name.clone())
            .or_else(|| unique.as_ref().map(|u| u.name.clone()))
            .or_else(|| pkey.as_ref().map(|u| u.name.clone()))
            .or_else(|| fk.as_ref().map(|f| f.name.clone()));
        if let Some(cname) = cname {
            let same_check = |c: &CheckDef| {
                check
                    .as_ref()
                    .map(|n| n.name == c.name && format!("{:?}", n.expr) == format!("{:?}", c.expr))
                    .unwrap_or(false)
            };
            let same_unique = |u: &UniqueDef| {
                unique
                    .as_ref()
                    .map(|n| n.name == u.name && n.cols == u.cols)
                    .unwrap_or(false)
                    || pkey
                        .as_ref()
                        .map(|n| n.name == u.name && n.cols == u.cols)
                        .unwrap_or(false)
            };
            let same_fk = |f: &FkDef| {
                fk.as_ref()
                    .map(|n| n.name == f.name && n.cols == f.cols && n.ref_table == f.ref_table)
                    .unwrap_or(false)
            };
            let dup = t.checks.iter().any(|c| c.name == cname && !same_check(c))
                || t.uniques.iter().any(|u| u.name == cname && !same_unique(u))
                || t.fks.iter().any(|f| f.name == cname && !same_fk(f))
                || t.pkey
                    .as_ref()
                    .map(|u| u.name == cname && !same_unique(u))
                    .unwrap_or(false);
            if dup {
                // PG19 AddConstraint name collision is
                // ERRCODE_DUPLICATE_OBJECT (42710).
                return Err(exec_err(
                    "42710",
                    format!(
                        "constraint \"{}\" for relation \"{}\" already exists",
                        cname, name
                    ),
                ));
            }
        }
    }
    let mut next = t.clone();
    let meta = TableMeta::of(&next);
    // v0.76: `ADD CONSTRAINT name NOT NULL col [NOT VALID]`. With NOT
    // VALID, existing rows are not validated (PG19). Without it, verify
    // no existing visible row has a NULL in the column. (Done here, before
    // the CHECK validation below, so the `t` borrow ends before
    // `check_row_constraints` needs `&mut eng`.)
    let notnull_to_add: Option<CheckDef> = if let Some(n) = notnull {
        // v2.27: PG19 StoreRelNotNull (pg_constraint.c) — a column
        // carries at most ONE not-null constraint, found BY COLUMN.
        // An ADD over an existing one is decided by, in order:
        // (1) NO INHERIT status mismatch -> error; (2) existing is
        // NOT VALID and the new one wants valid -> error; (3) a
        // direct (non-propagated) add whose effective name differs
        // from the existing constraint's name -> error; otherwise
        // the ADD merges into the existing constraint.
        let col_idx0 = meta.column_index(&n.col);
        let ex_pos = next.checks.iter().position(|x| {
            x.kind == crate::sql::CheckKind::NotNull
                && crate::sql::check_expr_column(&x.expr).as_deref() == Some(n.col.as_str())
        });
        let flag_nn = col_idx0
            .map(|ci| t.not_null.get(ci).copied().unwrap_or(false))
            .unwrap_or(false);
        // v2.27: a flag-only not-null that exists solely because
        // the column is in the primary key does not count as an
        // existing constraint for these rules: PG19 materializes
        // the primary key's not-null in the rewrite phase, AFTER
        // the ADD CONSTRAINT pass, so an explicitly named
        // replacement in the same statement is preferred
        // (alter_table.sql atacc1). Known modeling gap: the same
        // add issued standalone over a PK column's implicit
        // not-null succeeds here where PG errors 55000, because
        // this engine never materializes the PK's nn record.
        let pk_implied_only = ex_pos.is_none()
            && next
                .pkey
                .as_ref()
                .is_some_and(|p| p.cols.iter().any(|c| c == &n.col));
        if ex_pos.is_some() || (flag_nn && !pk_implied_only) {
            let (ex_name, ex_no_inherit, ex_not_valid) = match ex_pos {
                Some(i) => (
                    next.checks[i].name.clone(),
                    next.checks[i].no_inherit,
                    next.checks[i].not_valid,
                ),
                None => (synth_nn_name(name, &n.col), false, false),
            };
            if n.no_inherit != ex_no_inherit {
                return Err(exec_err(
                    "55000",
                    format!(
                        "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"",
                        ex_name, name
                    ),
                ));
            }
            if ex_pos.is_some() && ex_not_valid && !n.not_valid {
                return Err(exec_err(
                    "55000",
                    format!(
                        "incompatible NOT VALID constraint \"{}\" on relation \"{}\"",
                        ex_name, name
                    ),
                ));
            }
            let propagating = ADD_CONSTRAINT_PROPAGATING.with(|c| c.get());
            let eff_name = if n.name.is_empty() {
                synth_nn_name(name, &n.col)
            } else {
                n.name.clone()
            };
            if !propagating && eff_name != ex_name {
                return Err(exec_err(
                    "55000",
                    format!(
                        "cannot create not-null constraint \"{}\" on column \"{}\" of table \"{}\"",
                        eff_name, n.col, name
                    ),
                ));
            }
            let part_child = super::locality::is_partition_child(&next);
            if let Some(i) = ex_pos {
                next.checks[i].is_local = !part_child;
                None
            } else if !propagating && !n.name.is_empty() && eff_name == ex_name {
                // The add names the flag-only constraint (the 683
                // case): PG materializes it under that name.
                Some(CheckDef {
                    name: n.name.clone(),
                    expr: crate::sql::Expr::IsNull {
                        expr: Box::new(crate::sql::Expr::Column {
                            table: None,
                            name: n.col.clone(),
                        }),
                        neg: true,
                    },
                    not_valid: false,
                    kind: crate::sql::CheckKind::NotNull,
                    no_inherit: n.no_inherit,
                    enforced: true,
                    is_local: true,
                })
            } else {
                // Flag-only merge: a direct add also makes the
                // column's not-null local (plain tables only).
                if !part_child {
                    if let Some(ci) = col_idx0 {
                        next.set_nn_local(ci, true);
                    }
                }
                None
            }
        } else if !n.name.is_empty() && table_has_constraint(&next, &n.name) {
            return Err(exec_err(
                "42710",
                format!("constraint \"{}\" already exists", n.name),
            ));
        } else {
            // v1.97: PG19 — NO INHERIT not-null constraints are not
            // allowed on partitioned tables.
            if n.no_inherit && t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
                return Err(exec_err(
                    "42P16",
                    "not-null constraints on partitioned tables cannot be NO INHERIT".to_string(),
                ));
            }
            // v1.97: PG19 — adding an inheritable not-null constraint
            // over a column that already has a NO INHERIT one fails
            // ("cannot change NO INHERIT status ...").
            if !n.no_inherit {
                for c in &t.checks {
                    if c.kind == crate::sql::CheckKind::NotNull && c.no_inherit {
                        let mut refs: Vec<(Option<String>, String)> = Vec::new();
                        crate::sql::collect_col_refs(&c.expr, &mut refs);
                        if refs.iter().any(|(_, r)| r == &n.col) {
                            return Err(exec_err(
                                "42P16",
                                format!(
                                    "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"",
                                    c.name, name
                                ),
                            ));
                        }
                    }
                }
            }
            let col_idx = meta.column_index(&n.col).ok_or_else(|| {
                exec_err(
                    "42703",
                    format!(
                        "column \"{}\" of relation \"{}\" does not exist",
                        n.col, name
                    ),
                )
            })?;
            if !n.not_valid {
                for r in t
                    .rows
                    .iter()
                    .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
                {
                    if r.values.get(col_idx) == Some(&crate::storage::Value::Null) {
                        return Err(exec_err(
                            "23502",
                            format!("column \"{}\" contains null values", n.col),
                        ));
                    }
                }
            }
            // Record as a check-like constraint for DROP CONSTRAINT
            // visibility. check_row_constraints evaluates it on every future
            // write, so NOT NULL is enforced going forward (like PG19);
            // NOT VALID only skipped the existing-row scan above.
            Some(CheckDef {
                name: n.name.clone(),
                expr: crate::sql::Expr::IsNull {
                    expr: Box::new(crate::sql::Expr::Column {
                        table: None,
                        name: n.col.clone(),
                    }),
                    neg: true,
                },
                not_valid: n.not_valid,
                kind: crate::sql::CheckKind::NotNull,
                no_inherit: n.no_inherit,
                enforced: true,
                // v2.27: propagated copies land non-local.
                is_local: !ADD_CONSTRAINT_PROPAGATING.with(|c| c.get()),
            })
        }
    } else {
        None
    };
    // v2.27: PG19 invariant — a not-null constraint record and the
    // column's attnotnull flag are two views of one fact
    // (StoreRelNotNull always pairs with set_attnotnull). The ADD
    // CONSTRAINT path historically only stored the record, which
    // left the flag unset and broke every flag consumer (the
    // locality derivation among them). Land them together: on a
    // false->true transition the column's not-null locality is the
    // add's own (direct = local, propagated = inherited).
    if let Some(n) = notnull {
        if let Some(ci) = next.column_index(&n.col) {
            if next.not_null.len() <= ci {
                next.not_null.resize(next.columns.len(), false);
            }
            if !next.not_null[ci] {
                next.not_null[ci] = true;
                let propagating = ADD_CONSTRAINT_PROPAGATING.with(|c| c.get());
                next.set_nn_local(ci, !propagating);
            }
        }
    }
    // v2.27: an ADD restating an inherited constraint's exact
    // definition MERGES with the stored copy (PG19
    // MergeWithExistingConstraint) instead of erroring 42710: on a
    // plain-inheritance child the merged copy becomes local; on a
    // partition child it stays non-local. The flag records that the
    // check branch below must not push a duplicate.
    let mut check_merged = false;
    if let Some(c) = check {
        validate_constraint_expr(&c.expr, "CHECK").map_err(sql_err)?;
        let part_child = super::locality::is_partition_child(&next);
        // v2.27: snapshot the merge candidate's flags first — PG19
        // MergeWithExistingConstraint (heap.c) rejects the merge
        // outright in three conflict cases before any locality
        // update happens.
        let ex_flags = next
            .checks
            .iter()
            .find(|x| x.name == c.name && x.kind == c.kind)
            .filter(|x| format!("{:?}", x.expr) == format!("{:?}", c.expr))
            .map(|x| (x.no_inherit, x.not_valid, x.enforced));
        if let Some((ex_no_inherit, ex_not_valid, ex_enforced)) = ex_flags {
            if ex_no_inherit {
                return Err(exec_err(
                    "42P16",
                    format!(
                        "constraint \"{}\" conflicts with non-inherited constraint on relation \"{}\"",
                        c.name, name
                    ),
                ));
            }
            let ex_inh = super::locality::con_inhcount(
                &eng.db,
                ctx.snap,
                &ctx.all_xids,
                ctx.session,
                &next,
                &super::locality::ConRef::Check(c.name.clone()),
            );
            if ex_inh > 0 && c.no_inherit {
                return Err(exec_err(
                    "42P16",
                    format!(
                        "constraint \"{}\" conflicts with inherited constraint on relation \"{}\"",
                        c.name, name
                    ),
                ));
            }
            // PG19's rule is about an initially-valid ENFORCED
            // definition merging into a NOT VALID copy: a NOT
            // ENFORCED add is never initially valid in that sense
            // and merges freely (inherit.sql inh_check_constraint9).
            if c.enforced && !c.not_valid && ex_enforced && ex_not_valid {
                return Err(exec_err(
                    "42P16",
                    format!(
                        "constraint \"{}\" conflicts with NOT VALID constraint on relation \"{}\"",
                        c.name, name
                    ),
                ));
            }
            let propagating = ADD_CONSTRAINT_PROPAGATING.with(|f| f.get());
            if (propagating && c.enforced && !ex_enforced)
                || (!propagating && !c.enforced && ex_enforced)
            {
                return Err(exec_err(
                    "42P16",
                    format!(
                        "constraint \"{}\" conflicts with NOT ENFORCED constraint on relation \"{}\"",
                        c.name, name
                    ),
                ));
            }
        }
        if let Some(ex) = next
            .checks
            .iter_mut()
            .find(|x| x.name == c.name && x.kind == c.kind)
        {
            if format!("{:?}", ex.expr) == format!("{:?}", c.expr) {
                // PG19 MergeWithExistingConstraint: a plain child
                // merge makes the copy local; a PARTITION child merge
                // forces it non-local (conislocal is always false for
                // merged constraints on partitions).
                ex.is_local = !part_child;
                // v2.43: an ENFORCED local definition merging into a
                // NOT ENFORCED inherited copy upgrades the copy to
                // ENFORCED and marks it validated — the incoming
                // NOT VALID flag is ignored on merge (PG19 heap.c;
                // inherit.sql inh_check_constraint10). The reverse
                // asymmetry was rejected above.
                if c.enforced && !ex.enforced {
                    ex.enforced = true;
                    ex.not_valid = false;
                }
                check_merged = true;
            }
        }
        if !check_merged && table_has_constraint(&next, &c.name) {
            return Err(exec_err(
                "42710",
                format!("constraint \"{}\" already exists", c.name),
            ));
        }
        let mut refs = Vec::new();
        collect_col_refs(&c.expr, &mut refs);
        for (qual, r) in &refs {
            // v2.56: a bare reference to the table's own leaf name
            // is a whole-row variable, not a column.
            if qual.is_none() && r.eq_ignore_ascii_case(name.rsplit('.').next().unwrap_or(name)) {
                continue;
            }
            if meta.column_index(r).is_none() {
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" does not exist", r),
                ));
            }
        }
        // Existing rows must satisfy the new CHECK — unless it is
        // NOT VALID or NOT ENFORCED (v2.16: PG19 ATAddConstraint
        // skips the initial scan for both; the pre-v2.16 code
        // validated unconditionally, so ADD ... CHECK ... NOT
        // VALID failed 23514 on violating rows).
        if !check_merged && !c.not_valid && c.enforced {
            let mut probe = next.clone();
            probe.checks.push(c.clone());
            let probe_meta = TableMeta::of(&probe);
            let old_rows: Vec<Row> = t
                .rows
                .iter()
                .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
                .map(|r| r.values.clone())
                .collect();
            for values in &old_rows {
                check_row_constraints(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    &probe_meta,
                    name,
                    values,
                )?;
            }
        }
        if !check_merged {
            next.checks.push(c.clone());
        }
    }
    // v0.76: push the NOT NULL check-like constraint (validated above).
    if let Some(nn) = notnull_to_add {
        next.checks.push(nn);
    }
    if let Some(u) = unique {
        if table_has_constraint(&next, &u.name) {
            return Err(exec_err(
                "42710",
                format!("constraint \"{}\" already exists", u.name),
            ));
        }
        for c in &u.cols {
            if next.column_index(c).is_none() {
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" of relation \"{}\" does not exist", c, name),
                ));
            }
        }
        if u.without_overlaps {
            crate::exec::create::validate_wo_table_types(eng, &next, u)?;
            crate::exec::indexes::validate_without_overlaps_existing(
                &next,
                name,
                u,
                ctx.snap,
                &ctx.all_xids,
            )?;
        }
        next.uniques.push(u.clone());
        alter_swap(eng, ctx, name, None, next, None)?;
        if eng.db.is_temp_table(ctx.session, name) {
            // v0.77: temp tables have no backing global indexes (v0.22);
            // duplicates are checked by scanning the rows.
            temp_unique_dup_check(eng, ctx, name, &u.name, &u.cols, u.nulls_not_distinct)?;
        } else {
            create_constraint_index(
                eng,
                ctx,
                name,
                &u.name,
                &u.cols,
                true,
                u.nulls_not_distinct,
                &u.include,
                u.without_overlaps,
            )?;
        }
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    if let Some(pk) = pkey {
        if table_has_constraint(&next, &pk.name) {
            return Err(exec_err(
                "42710",
                format!("constraint \"{}\" already exists", pk.name),
            ));
        }
        if next.pkey.is_some() {
            return Err(exec_err(
                "42P16",
                "multiple primary keys for table".to_string(),
            ));
        }
        for c in &pk.cols {
            if next.column_index(c).is_none() {
                return Err(exec_err(
                    "42703",
                    format!("column \"{}\" of relation \"{}\" does not exist", c, name),
                ));
            }
        }
        // v2.43: PG19 ATExecAddIndexConstraint funnels SET NOT NULL
        // into every inheritance descendant for the key columns
        // (inherit.sql inh_nn_lvl1..3: a descendant's NO INHERIT
        // not-null blocks the whole ADD with 55000). Done before
        // the parent's own swap so a failure leaves no partial PK.
        {
            let descs = inheritance_descendants(&eng.db, name);
            for d in &descs {
                if d == name {
                    continue;
                }
                // inheritance_descendants scans raw version lists,
                // tombstoned (dropped) tables included; skip any
                // descendant not visible to this statement, like
                // the other tolerant walkers do.
                if eng
                    .db
                    .find_table(d, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_none()
                {
                    continue;
                }
                for c in &pk.cols {
                    set_not_null_impl(eng, ctx, d, c, true, false, false)?;
                }
            }
        }
        // v2.05: PG19 — ADD PRIMARY KEY implies NOT NULL on the key
        // columns (and fails 23502 when existing rows hold NULL).
        // Without this, REPLICA IDENTITY USING INDEX on an
        // ALTER-added PK always failed 42809 "column is nullable".
        for c in &pk.cols {
            let ci = next.column_index(c).expect("checked above");
            for r in next
                .rows
                .iter()
                .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
            {
                if r.values.get(ci) == Some(&crate::storage::Value::Null) {
                    return Err(exec_err(
                        "23502",
                        format!(
                            "column \"{}\" of relation \"{}\" contains null values",
                            c, name
                        ),
                    ));
                }
            }
            if let Some(nn) = next.not_null.get_mut(ci) {
                *nn = true;
            }
        }
        if pk.without_overlaps {
            crate::exec::create::validate_wo_table_types(eng, &next, pk)?;
            crate::exec::indexes::validate_without_overlaps_existing(
                &next,
                name,
                pk,
                ctx.snap,
                &ctx.all_xids,
            )?;
        }
        next.pkey = Some(pk.clone());
        alter_swap(eng, ctx, name, None, next, None)?;
        if eng.db.is_temp_table(ctx.session, name) {
            // v0.77: temp tables have no backing global indexes (v0.22).
            temp_unique_dup_check(eng, ctx, name, &pk.name, &pk.cols, false)?;
        } else {
            create_constraint_index(
                eng,
                ctx,
                name,
                &pk.name,
                &pk.cols,
                true,
                false,
                &pk.include,
                pk.without_overlaps,
            )?;
        }
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    if let Some(f) = fk {
        if table_has_constraint(&next, &f.name) {
            return Err(exec_err(
                "42710",
                format!("constraint \"{}\" already exists", f.name),
            ));
        }
        validate_fk_def(eng, ctx, name, f)?;
        // v2.15: PG validates existing rows at ADD time unless the
        // constraint is NOT VALID or NOT ENFORCED (the pre-v2.15
        // code skipped the scan entirely, so an instant MATCH FULL
        // violation sailed through). Partitioned children hold the
        // rows in their leaves — validate every descendant too.
        if !f.not_valid && f.enforced {
            let mut targets = vec![name.to_string()];
            targets.extend(partition_descendants(eng, ctx, name));
            for tgt in &targets {
                let Some(tt) = eng
                    .db
                    .find_table(tgt, ctx.snap, &ctx.all_xids, ctx.session)
                    .cloned()
                else {
                    continue;
                };
                validate_fk_rows(eng, ctx, &tt, tgt, f)?;
            }
        }
        next.fks.push(f.clone());
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// Drop a single constraint by name on a table (used by DROP CONSTRAINT and
/// by CASCADE paths). Returns the dropped constraint's backing index name,
/// if any.
pub(crate) fn alter_drop_constraint_internal(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    con: &str,
) -> Result<(), ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?;
    let mut next = t.clone();
    let mut backing_index: Option<String> = None;
    let mut found = false;
    // v0.70: partition children carry per-table backing index names
    // (see `constraint_index_name`).
    let is_child = next.partition.as_ref().is_some_and(|p| p.parent.is_some());
    // v2.27: PG19 refuses to drop the not-null constraint of a
    // primary-key column (tablecmds.c: "column %s is in a primary
    // key", 42P16) — DROP CONSTRAINT on a not-null funnels through
    // the same check as ALTER COLUMN DROP NOT NULL.
    let nn_pk_guard = |tbl: &Table, col: &str| -> Result<(), ExecError> {
        if tbl
            .pkey
            .as_ref()
            .is_some_and(|p| p.cols.iter().any(|c| c == col))
        {
            return Err(exec_err(
                "42P16",
                format!("column \"{}\" is in a primary key", col),
            ));
        }
        Ok(())
    };
    if let Some(pos) = next.checks.iter().position(|c| c.name == con) {
        // v2.27: dropping a NOT NULL constraint record clears the
        // column's not-null flag (PG19 dropconstraint_internal resets
        // attnotnull), unless another not-null record for the column
        // survives.
        if next.checks[pos].kind == crate::sql::CheckKind::NotNull {
            if let Some(col) = crate::sql::check_expr_column(&next.checks[pos].expr) {
                nn_pk_guard(&next, &col)?;
            }
        }
        let removed = next.checks.remove(pos);
        found = true;
        if removed.kind == crate::sql::CheckKind::NotNull {
            if let Some(col) = crate::sql::check_expr_column(&removed.expr) {
                let other = next.checks.iter().any(|c| {
                    c.kind == crate::sql::CheckKind::NotNull
                        && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col.as_str())
                });
                if !other {
                    if let Some(ci) = next.column_index(&col) {
                        if next.not_null.len() <= ci {
                            next.not_null.resize(next.columns.len(), false);
                        }
                        next.not_null[ci] = false;
                        next.set_nn_local(ci, true);
                    }
                }
            }
        }
    }
    // v2.27: the synthesized not-null name of a flag-only column
    // (its pg_constraint row name) drops the not-null too.
    if !found {
        if let Some(super::locality::ConRef::NotNull(col)) =
            resolve_drop_ref_named(&next, name, con)
        {
            nn_pk_guard(&next, &col)?;
            if let Some(ci) = next.column_index(&col) {
                if next.not_null.len() <= ci {
                    next.not_null.resize(next.columns.len(), false);
                }
                next.not_null[ci] = false;
                next.set_nn_local(ci, true);
                found = true;
            }
        }
    }
    if !found {
        if let Some(pos) = next.uniques.iter().position(|u| u.name == con) {
            backing_index = Some(constraint_index_name(
                name,
                &next.uniques[pos],
                false,
                is_child,
            ));
            next.uniques.remove(pos);
            found = true;
        }
    }
    if !found {
        if next.pkey.as_ref().is_some_and(|p| p.name == con) {
            let pk = next.pkey.as_ref().expect("checked above");
            backing_index = Some(constraint_index_name(name, pk, true, is_child));
            next.pkey = None;
            found = true;
        }
    }
    if !found {
        if let Some(pos) = next.fks.iter().position(|f| f.name == con) {
            next.fks.remove(pos);
            found = true;
        }
    }
    if !found {
        return Err(exec_err(
            "42704",
            format!(
                "constraint \"{}\" of relation \"{}\" does not exist",
                con, name
            ),
        ));
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    // v0.77: temp tables have no backing global indexes — never drop a
    // same-named permanent table's index when the temp table shadows it.
    if !eng.db.is_temp_table(ctx.session, name) {
        if let Some(ix) = backing_index {
            // v2.55: resolve under the owning table's storage key.
            let key = eng.db.index_storage_key(name, &ix);
            if eng.db.find_index(&key, ctx.snap, &ctx.all_xids).is_some() {
                drop_index_internal(eng, ctx, &key)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn alter_drop_constraint(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    con: &str,
    cascade: bool,
) -> Result<ExecResult, ExecError> {
    // RESTRICT: refuse if other tables' FKs depend on this constraint
    // (unique/pkey backing an FK). CASCADE: drop those FKs too.
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?;
    let is_uniqueish =
        t.uniques.iter().any(|u| u.name == con) || t.pkey.as_ref().is_some_and(|p| p.name == con);
    // v0.77: temp tables are session-local — no other catalog table's
    // FK can reference one's constraints; skip the global scan so a
    // shadowed permanent table's FKs are never touched.
    if is_uniqueish && !eng.db.is_temp_table(ctx.session, name) {
        let mut dep_fks: Vec<(String, String)> = Vec::new();
        for (tname, vs) in &eng.db.tables {
            if tname == name {
                continue;
            }
            let Some(ot) = vs
                .iter()
                .find(|tt| crate::storage::table_visible(tt, ctx.snap, &ctx.all_xids))
            else {
                continue;
            };
            for fk in &ot.fks {
                if fk.ref_table == name {
                    dep_fks.push((tname.clone(), fk.name.clone()));
                }
            }
        }
        if !dep_fks.is_empty() && !cascade {
            return Err(exec_err(
                "2BP01",
                format!(
                    "cannot drop constraint {} because other objects depend on it",
                    con
                ),
            ));
        }
        for (tname, fk_name) in &dep_fks {
            alter_drop_constraint_internal(eng, ctx, tname, fk_name)?;
        }
    }
    alter_drop_constraint_internal(eng, ctx, name, con)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.03: ALTER COLUMN SET/DROP NOT NULL (PG19 ATExecSetNotNull /
/// ATExecDropNotNull). SET validates existing visible rows (23502
/// when a NULL is present); a primary-key column cannot DROP its
/// NOT NULL (PG keeps PK columns not-null).
pub(crate) fn alter_set_not_null(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    set: bool,
    only: bool,
) -> Result<ExecResult, ExecError> {
    set_not_null_impl(eng, ctx, name, col, set, only, true)
}

/// v2.27: SET/DROP NOT NULL with PG19 inheritance recursion
/// (ATExecSetNotNull / ATExecDropNotNull both funnel into the
/// constraint-locality machinery). `top` is true for the
/// user-addressed table; recursive calls pass false.
fn set_not_null_impl(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    set: bool,
    only: bool,
    top: bool,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let ci = t.column_index(col).ok_or_else(|| {
        exec_err(
            "42703",
            format!("column \"{}\" of relation \"{}\" does not exist", col, name),
        )
    })?;
    // v2.43: PG19 checks ownership on every table the recursion
    // touches (ATSimplePermissions in ATExecSetNotNull /
    // ATExecDropNotNull): alice's DROP NOT NULL on inh_parent
    // fails on bob's inh_child (42501), while bob — a member of
    // alice's role — succeeds on both.
    if !top {
        super::privilege::require_table_owner(eng, ctx, name)?;
    }
    let refnn = super::locality::ConRef::NotNull(col.to_string());
    // v2.28: PG19 ATExecDropNotNull — an identity column must stay
    // NOT NULL while it is an identity column (55000). Only the
    // user-addressed table is checked; recursion into partition
    // children of an identity parent is unreachable because the
    // parent check fires first.
    if !set && top && t.identity_at(ci) != 0 {
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" is an identity column",
                col, name
            ),
        ));
    }
    if set {
        // v2.54: PG19 ATExecSetNotNull — SET NOT NULL with ONLY on a
        // PARTITIONED table that has children is refused: the
        // not-null constraint must be added to child tables too
        // (42P16, ERRCODE_INVALID_TABLE_DEFINITION). For plain
        // inheritance PG19 does NOT refuse: the constraint is simply
        // created NO INHERIT (children keep their own state), so an
        // ONLY SET on an inheritance parent succeeds locally.
        if top && only {
            let partitioned_with_children = t
                .partition
                .as_ref()
                .is_some_and(|p| p.is_partitioned && !p.children.is_empty());
            if partitioned_with_children {
                return Err(exec_err(
                    "42P16",
                    "constraint must be added to child tables too".to_string(),
                ));
            }
        }
        // v2.43: PG19 ATExecSetNotNull — an existing NO INHERIT
        // not-null constraint on the column cannot be made
        // inheritable by SET NOT NULL (or by the ADD PRIMARY KEY /
        // UNIQUE recursion that funnels through here); 55000 naming
        // the constraint, at whichever level of the tree it sits.
        if let Some(rec) = t.checks.iter().find(|c| {
            c.kind == crate::sql::CheckKind::NotNull
                && c.no_inherit
                && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col)
        }) {
            return Err(exec_err(
                "55000",
                format!(
                    "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"",
                    rec.name, name
                ),
            ));
        }
        if !t.not_null.get(ci).copied().unwrap_or(false) {
            for r in t
                .rows
                .iter()
                .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
            {
                if r.values.get(ci) == Some(&crate::storage::Value::Null) {
                    return Err(exec_err(
                        "23502",
                        format!(
                            "column \"{}\" of relation \"{}\" contains null values",
                            col, name
                        ),
                    ));
                }
            }
            let mut next = t.clone();
            if next.not_null.len() <= ci {
                next.not_null.resize(next.columns.len(), false);
            }
            next.not_null[ci] = true;
            // A directly addressed SET is a local definition; a
            // recursed SET is an inherited one.
            next.set_nn_local(ci, top);
            // A named not-null record arriving by recursion is
            // non-local too (its stored copy was cloned at CREATE /
            // ATTACH time with the bit already set; nothing to do).
            alter_swap(eng, ctx, name, None, next, None)?;
        }
        // Recurse into every direct child (both link kinds).
        if !only {
            for child in all_direct_children(eng, ctx, name) {
                set_not_null_impl(eng, ctx, &child, col, true, false, false)?;
            }
        }
    } else {
        if t.pkey
            .as_ref()
            .is_some_and(|p| p.cols.iter().any(|c| c == col))
        {
            return Err(exec_err(
                "0A000",
                format!(
                    "column \"{}\" is in a primary key and cannot be dropped NOT NULL",
                    col
                ),
            ));
        }
        if top {
            // PG19: a direct DROP NOT NULL on an inherited not-null
            // fails — 42P16 with the partition-specific message for
            // partition children, else the inherited-constraint one.
            let inh = super::locality::con_inhcount(
                &eng.db,
                ctx.snap,
                &ctx.all_xids,
                ctx.session,
                &t,
                &refnn,
            );
            if inh > 0 {
                if super::locality::is_partition_child(&t) {
                    return Err(exec_err(
                        "42P16",
                        format!("column \"{}\" is marked NOT NULL in parent table", col),
                    ));
                }
                let bare = name.rsplit('.').next().unwrap_or(name);
                let cname = super::locality::con_stored_name(&t, &refnn)
                    .unwrap_or_else(|| synth_nn_name(name, col));
                return Err(exec_err(
                    "42P16",
                    format!(
                        "cannot drop inherited constraint \"{}\" of relation \"{}\"",
                        cname, bare
                    ),
                ));
            }
        }
        // PG19: an already-nullable column is an immediate no-op —
        // in particular the drop does NOT recurse in that case.
        let had_nn = t.not_null.get(ci).copied().unwrap_or(false);
        if had_nn {
            let mut next = t.clone();
            if next.not_null.len() <= ci {
                next.not_null.resize(next.columns.len(), false);
            }
            next.not_null[ci] = false;
            next.set_nn_local(ci, true);
            // The not-null constraint record goes with the flag
            // (PG19 dropconstraint_internal deletes the row).
            next.checks.retain(|c| {
                !(c.kind == crate::sql::CheckKind::NotNull
                    && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col))
            });
            alter_swap(eng, ctx, name, None, next, None)?;
        }
        // Children: ONLY localizes; a recursing drop clears a child
        // whose not-null is now purely inherited-from-nobody and not
        // locally defined, and recurses from there.
        for child in if had_nn {
            all_direct_children(eng, ctx, name)
        } else {
            Vec::new()
        } {
            let Some(ct) = eng
                .db
                .find_table(&child, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned()
            else {
                continue;
            };
            if !ct
                .not_null
                .get(ct.column_index(col).unwrap_or(usize::MAX))
                .copied()
                .unwrap_or(false)
            {
                continue;
            }
            let inh = super::locality::con_inhcount(
                &eng.db,
                ctx.snap,
                &ctx.all_xids,
                ctx.session,
                &ct,
                &refnn,
            );
            if only {
                if inh == 0 {
                    localize_constraint(eng, ctx, &child, &refnn)?;
                }
            } else if inh == 0 && !super::locality::stored_is_local(&ct, &refnn) {
                set_not_null_impl(eng, ctx, &child, col, false, false, false)?;
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.34: rebuild every maintained index on `tname` from the
/// table's current rows. A generated-column rewrite (SET/DROP
/// EXPRESSION) changes stored values in place; index trees keyed
/// on the old values would otherwise go stale (PG rebuilds the
/// affected indexes as part of the rewrite). Mirrors the undo
/// path's rebuild in storage.rs, plus the temp index map.
fn rebuild_table_indexes(eng: &mut Engine, ctx: &StmtCtx, tname: &str) {
    let Some(t) = eng
        .db
        .find_table(tname, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return;
    };
    let rows: Vec<(Row, u64)> = t.rows.iter().map(|r| (r.values.clone(), r.id)).collect();
    if eng.db.is_temp_table(ctx.session, tname) {
        if let Some(m) = eng.db.temp_indexes.get_mut(&ctx.session) {
            for ix in m.values_mut() {
                if ix.def.table == tname && ix.def.dropped_xmax == 0 && ix.def.planner_usable {
                    ix.tree.clear();
                    for (values, id) in &rows {
                        let key = ix.key_for(values);
                        ix.insert(key, *id);
                    }
                }
            }
        }
        return;
    }
    for ix in eng.db.indexes.values_mut() {
        if ix.def.table == tname && ix.def.dropped_xmax == 0 && ix.def.planner_usable {
            ix.tree.clear();
            for (values, id) in &rows {
                let key = ix.key_for(values);
                ix.insert(key, *id);
            }
        }
    }
}

/// v2.05: ALTER COLUMN c SET EXPRESSION AS (expr) / DROP EXPRESSION
/// [IF EXISTS] (PG19 tablecmds.c AT_SetExpression /
/// AT_DropExpression). A non-generated column is 55000
/// (ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "is not a generated
/// column"); DROP EXPRESSION IF EXISTS on one is a no-op success
/// (PG emits a NOTICE). SET on a STORED column rewrites live rows
/// with the new expression; DROP on a VIRTUAL column materializes
/// the computed values into the rows before clearing the marker.
/// v2.56: recompute a table's visible rows under `meta` in strict
/// mode, as RowVersions (SET EXPRESSION revalidation probes: the
/// catalog is not touched, only the values are checked).
fn computed_probe_rows(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    src: &crate::storage::Table,
    meta: &TableMeta,
) -> Result<Vec<crate::storage::RowVersion>, ExecError> {
    let mut out = Vec::new();
    for rv in &src.rows {
        if row_visible(rv, ctx.snap, &ctx.all_xids) {
            let mut cells = rv.values.to_vec();
            compute_generated_columns_strict(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                meta,
                &mut cells,
            )?;
            out.push(crate::storage::RowVersion {
                values: crate::storage::Row::new(cells),
                ..rv.clone()
            });
        }
    }
    Ok(out)
}

/// v2.56: PG19 SET EXPRESSION revalidation over probe rows:
/// NOT NULL columns must stay non-null (23502, "contains null
/// values") and every enforced CHECK must hold (23514, "is
/// violated by some row"). `leaf` is the relation name used in the
/// messages (the partition's own name for descendants).
fn revalidate_probe_rows(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    leaf: &str,
    probe: &crate::storage::Table,
) -> Result<(), ExecError> {
    for rv in &probe.rows {
        for (i, (cn, _)) in probe.columns.iter().enumerate() {
            if probe.not_null.get(i).copied().unwrap_or(false)
                && matches!(rv.values.get(i), Some(Value::Null) | None)
            {
                return Err(exec_err(
                    "23502",
                    format!(
                        "column \"{}\" of relation \"{}\" contains null values",
                        cn, leaf
                    ),
                ));
            }
        }
    }
    for check in &probe.checks {
        if check.enforced {
            validate_check_rows(eng, ctx, probe, leaf, check)?;
        }
    }
    Ok(())
}

pub(crate) fn alter_column_expression(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    new_expr: Option<crate::sql::Expr>,
    if_exists: bool,
    only: bool,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let ci = t
        .columns
        .iter()
        .position(|(n, _)| n == col)
        .ok_or_else(|| {
            exec_err(
                "42703",
                format!("column \"{}\" of relation \"{}\" does not exist", col, name),
            )
        })?;
    let cur = t.gen_cols.get(ci).cloned().flatten();
    let Some((_, stored)) = cur else {
        if new_expr.is_none() && if_exists {
            return Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            });
        }
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" is not a generated column",
                col, name
            ),
        ));
    };
    if new_expr.is_none() {
        // v2.56: PG19 ATExecDropExpression guards, in PG's order:
        // an inherited column first, then ONLY-with-children, then
        // the virtual ban.
        if !t.att_is_local(ci) {
            return Err(exec_err(
                "42P16",
                "cannot drop generation expression from inherited column".to_string(),
            ));
        }
        if only
            && (!direct_inheritance_children(eng, ctx, name).is_empty()
                || t.partition.as_ref().is_some_and(|p| !p.children.is_empty()))
        {
            return Err(exec_err(
                "42P16",
                "ALTER TABLE / DROP EXPRESSION must be applied to child tables too".to_string(),
            ));
        }
        if !stored {
            return Err(exec_err_detail(
                "0A000",
                "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns",
                format!(
                    "Column \"{}\" of relation \"{}\" is a virtual generated column.",
                    col,
                    name.rsplit('.').next().unwrap_or(name)
                ),
            ));
        }
    } else if stored {
        // v2.56: PG19 — for STORED columns, SET EXPRESSION shares
        // the row-type dependency ban with ALTER COLUMN TYPE
        // (gtest31, bug #18970: the stored cases must fail
        // cleanly). VIRTUAL columns store nothing, and PG lets
        // their SET EXPRESSION through.
        check_rowtype_dependents(eng, ctx, name)?;
    }
    let mut next = t.clone();
    while next.gen_cols.len() < next.columns.len() {
        next.gen_cols.push(None);
    }
    match &new_expr {
        Some(e) => next.gen_cols[ci] = Some((e.clone(), stored)),
        None => next.gen_cols[ci] = None,
    }
    // Partition descendants: the leaves hold the rows. Their defs
    // do not carry gen_cols in this engine (the root's meta drives
    // generated computation for routed rows), so leaf row work
    // borrows the root's gen list and leaf catalogs stay untouched.
    let mut descendants: Vec<(String, crate::storage::Table)> = Vec::new();
    {
        let mut stack: Vec<String> = t
            .partition
            .as_ref()
            .map(|p| p.children.clone())
            .unwrap_or_default();
        while let Some(cname) = stack.pop() {
            if let Some(ct) = eng
                .db
                .find_table(&cname, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned()
            {
                if let Some(p) = &ct.partition {
                    stack.extend(p.children.iter().cloned());
                }
                descendants.push((cname, ct));
            }
        }
    }
    // The rewrite revalidates each row: a SET EXPRESSION that
    // would produce NULL in a NOT NULL generated column fails
    // 23502 (generated_stored gtestnn_parent), as does a DROP
    // EXPRESSION materializing NULLs into a NOT NULL column.
    fn rewrite_rows(
        eng: &mut Engine,
        ctx: &mut StmtCtx,
        tname: &str,
        tdef: &crate::storage::Table,
        compute_meta: &TableMeta,
        validate_meta: &TableMeta,
        swap_def: crate::storage::Table,
    ) -> Result<(), ExecError> {
        let mut new_rows: Vec<crate::storage::RowVersion> = Vec::with_capacity(tdef.rows.len());
        for rv in &tdef.rows {
            if row_visible(rv, ctx.snap, &ctx.all_xids) {
                let mut cells = rv.values.to_vec();
                compute_generated_columns(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    compute_meta,
                    &mut cells,
                )?;
                check_row_constraints(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    validate_meta,
                    tname,
                    &cells,
                )?;
                new_rows.push(crate::storage::RowVersion {
                    values: crate::storage::Row::new(cells),
                    xmin: ctx.write_xid,
                    xmax: 0,
                    ..rv.clone()
                });
            } else {
                new_rows.push(rv.clone());
            }
        }
        let r = alter_swap(eng, ctx, tname, None, swap_def, Some(new_rows));
        if r.is_ok() {
            // v2.34: the rewrite changed stored generated values;
            // index trees keyed on them must be rebuilt (PG does
            // this as part of the table rewrite).
            rebuild_table_indexes(eng, ctx, tname);
        }
        r
    }
    if new_expr.is_some() && stored {
        // SET on STORED: recompute with the NEW expression.
        let meta = TableMeta::of(&next);
        rewrite_rows(eng, ctx, name, &t, &meta, &meta, next.clone())?;
        for (lname, ldef) in &descendants {
            let mut cdef = ldef.clone();
            cdef.gen_cols = next.gen_cols.clone();
            let meta = TableMeta::of(&cdef);
            rewrite_rows(eng, ctx, lname, ldef, &meta, &meta, ldef.clone())?;
        }
    } else if new_expr.is_none() && !stored {
        // DROP on VIRTUAL: materialize with the OLD expression.
        let meta_old = TableMeta::of(&t);
        let meta_new = TableMeta::of(&next);
        rewrite_rows(eng, ctx, name, &t, &meta_old, &meta_new, next.clone())?;
        for (lname, ldef) in &descendants {
            let mut cdef = ldef.clone();
            cdef.gen_cols = t.gen_cols.clone();
            let meta_old = TableMeta::of(&cdef);
            let meta_new = TableMeta::of(ldef);
            rewrite_rows(eng, ctx, lname, ldef, &meta_old, &meta_new, ldef.clone())?;
        }
    } else if new_expr.is_some() {
        // SET on VIRTUAL stores no values, but PG19 still verifies
        // the new expression against existing rows: NOT NULL via
        // verify_new_notnull (23502) and CHECK constraints against
        // the recomputed rows (23514) — over the named table and
        // every partition leaf. v2.56: strict compute + full
        // revalidation (previously NOT NULL only).
        {
            let meta_new = TableMeta::of(&next);
            let mut probe = next.clone();
            probe.rows = computed_probe_rows(eng, ctx, &t, &meta_new)?;
            revalidate_probe_rows(eng, ctx, name.rsplit('.').next().unwrap_or(name), &probe)?;
            for (lname, ldef) in &descendants {
                let mut cdef = ldef.clone();
                cdef.gen_cols = next.gen_cols.clone();
                let meta_d = TableMeta::of(&cdef);
                let mut probe_d = ldef.clone();
                probe_d.rows = computed_probe_rows(eng, ctx, ldef, &meta_d)?;
                revalidate_probe_rows(
                    eng,
                    ctx,
                    lname.rsplit('.').next().unwrap_or(lname),
                    &probe_d,
                )?;
            }
        }
        alter_swap(eng, ctx, name, None, next, None)?;
    } else {
        alter_swap(eng, ctx, name, None, next, None)?;
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.28: shared lookup for the identity ALTER handlers.
fn identity_target(
    eng: &Engine,
    ctx: &StmtCtx,
    name: &str,
    col: &str,
) -> Result<(Table, usize), ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let ci = t.column_index(col).ok_or_else(|| {
        exec_err(
            "42703",
            format!("column \"{}\" of relation \"{}\" does not exist", col, name),
        )
    })?;
    Ok((t, ci))
}

/// v2.28: the partition-context guards shared by the identity ALTER
/// handlers (PG19 tablecmds.c: 42P16 family). `verb` is "add" /
/// "change" / "drop" wording per handler.
fn identity_partition_guard(t: &Table, only: bool, verb: &str) -> Result<(), ExecError> {
    if t.partition.as_ref().is_some_and(|p| p.parent.is_some()) {
        return Err(exec_err(
            "42P16",
            match verb {
                "add" => "cannot add identity to a column of a partition".to_string(),
                "drop" => "cannot drop identity from a column of a partition".to_string(),
                _ => "cannot change identity column of a partition".to_string(),
            },
        ));
    }
    if only && t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
        return Err(exec_err(
            "42P16",
            match verb {
                "add" => {
                    "cannot add identity to a column of only the partitioned table".to_string()
                }
                "drop" => {
                    "cannot drop identity from a column of only the partitioned table".to_string()
                }
                _ => "cannot change identity column of only the partitioned table".to_string(),
            },
        ));
    }
    Ok(())
}

/// v2.28: stamp (or clear, kind == 0) the identity flag + default on
/// every partition descendant of `name` for column `col`. The
/// descendants share the parent's sequence: setting passes the
/// parent's Nextval default; clearing removes the default too.
fn identity_propagate_partitions(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    kind: u8,
    parent_default: &Option<DefaultExpr>,
) -> Result<(), ExecError> {
    for child in partition_descendants(eng, ctx, name) {
        if eng.db.is_temp_table(ctx.session, &child) {
            continue;
        }
        let Some(ct) = eng
            .db
            .find_table(&child, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned()
        else {
            continue;
        };
        let Some(ci) = ct.column_index(col) else {
            continue;
        };
        let mut next = ct;
        while next.identity.len() < next.columns.len() {
            next.identity.push(0);
        }
        next.identity[ci] = kind;
        if ci < next.defaults.len() {
            next.defaults[ci] = if kind == 0 {
                None
            } else {
                parent_default.clone()
            };
        }
        alter_swap(eng, ctx, &child, None, next, None)?;
    }
    Ok(())
}

/// v2.28: `ALTER COLUMN c ADD GENERATED {ALWAYS|BY DEFAULT} AS
/// IDENTITY [(opts)]` (PG19 ATExecAddIdentity).
pub(crate) fn alter_add_identity(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    always: bool,
    opts: &crate::sql::SequenceOpts,
    only: bool,
) -> Result<ExecResult, ExecError> {
    let (t, ci) = identity_target(eng, ctx, name, col)?;
    identity_partition_guard(&t, only, "add")?;
    if t.identity_at(ci) != 0 {
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" is already an identity column",
                col, name
            ),
        ));
    }
    if !t.not_null.get(ci).copied().unwrap_or(false) {
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" must be declared NOT NULL before identity can be added",
                col, name
            ),
        ));
    }
    if t.defaults.get(ci).and_then(|d| d.as_ref()).is_some() {
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" already has a default value",
                col, name
            ),
        ));
    }
    let ctype = t.columns[ci].1;
    if !matches!(ctype, ColType::SmallInt | ColType::Int | ColType::BigInt) {
        return Err(exec_err(
            "42P16",
            "identity column type must be smallint, integer, or bigint".to_string(),
        ));
    }
    // PG19: existing NULLs block ADD GENERATED (23502).
    if t.rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        .any(|r| r.values.get(ci) == Some(&Value::Null))
    {
        return Err(exec_err(
            "23502",
            format!(
                "column \"{}\" of relation \"{}\" contains null values",
                col, name
            ),
        ));
    }
    let is_temp = eng.db.is_temp_table(ctx.session, name);
    let seq_name = create_identity_sequence(
        eng,
        ctx,
        name,
        col,
        ctype,
        opts,
        if is_temp { Some(ctx.session) } else { None },
    )?;
    let default = Some(DefaultExpr::Nextval(seq_name));
    let mut next = t.clone();
    while next.identity.len() < next.columns.len() {
        next.identity.push(0);
    }
    next.identity[ci] = if always { b'a' } else { b'd' };
    if ci < next.defaults.len() {
        next.defaults[ci] = default.clone();
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    identity_propagate_partitions(
        eng,
        ctx,
        name,
        col,
        if always { b'a' } else { b'd' },
        &default,
    )?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.28: `ALTER COLUMN c DROP IDENTITY [IF EXISTS]` (PG19
/// ATExecDropIdentity): drops the backing sequence and the default;
/// NOT NULL stays.
pub(crate) fn alter_drop_identity(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    if_exists: bool,
    only: bool,
) -> Result<ExecResult, ExecError> {
    let (t, ci) = identity_target(eng, ctx, name, col)?;
    identity_partition_guard(&t, only, "drop")?;
    if t.identity_at(ci) == 0 {
        if if_exists {
            return Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            });
        }
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" is not an identity column",
                col, name
            ),
        ));
    }
    let seq_name = match t.defaults.get(ci).and_then(|d| d.as_ref()) {
        Some(DefaultExpr::Nextval(sn)) => Some(sn.clone()),
        _ => None,
    };
    let mut next = t.clone();
    while next.identity.len() < next.columns.len() {
        next.identity.push(0);
    }
    next.identity[ci] = 0;
    if ci < next.defaults.len() {
        next.defaults[ci] = None;
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    identity_propagate_partitions(eng, ctx, name, col, 0, &None)?;
    if let Some(sn) = seq_name {
        drop_serial_sequence(eng, ctx, &sn)?;
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.28: `ALTER COLUMN c SET GENERATED ...` and/or identity
/// sequence-option alters (PG19 ATExecSetIdentity + the sequence
/// alters gram.y chains onto the same phrase).
pub(crate) fn alter_set_identity(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    generated: Option<bool>,
    opts: &crate::sql::SequenceOpts,
    only: bool,
) -> Result<ExecResult, ExecError> {
    let (t, ci) = identity_target(eng, ctx, name, col)?;
    identity_partition_guard(&t, only, "change")?;
    if t.identity_at(ci) == 0 {
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" is not an identity column",
                col, name
            ),
        ));
    }
    let seq_name = match t.defaults.get(ci).and_then(|d| d.as_ref()) {
        Some(DefaultExpr::Nextval(sn)) => Some(sn.clone()),
        _ => None,
    };
    if let Some(always) = generated {
        let kind = if always { b'a' } else { b'd' };
        let mut next = t.clone();
        while next.identity.len() < next.columns.len() {
            next.identity.push(0);
        }
        next.identity[ci] = kind;
        let default = next.defaults.get(ci).cloned().unwrap_or(None);
        alter_swap(eng, ctx, name, None, next, None)?;
        identity_propagate_partitions(eng, ctx, name, col, kind, &default)?;
    }
    if *opts != crate::sql::SequenceOpts::default() {
        if let Some(sn) = &seq_name {
            exec_alter_sequence(eng, ctx, sn, false, opts)?;
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.54: is this DEFAULT expression a compile-time constant (no
/// column refs, params, or function calls)? Only constants are
/// type-checked eagerly by PG19's cookDefault path here; anything
/// else keeps the historical lazy evaluation.
pub(crate) fn default_expr_is_constant(e: &crate::sql::Expr) -> bool {
    use crate::sql::Expr;
    match e {
        Expr::Literal(_) => true,
        Expr::Cast { expr, .. } | Expr::CastNamed { expr, .. } | Expr::Collate { expr, .. } => {
            default_expr_is_constant(expr)
        }
        Expr::Arith { left, right, .. } => {
            default_expr_is_constant(left) && default_expr_is_constant(right)
        }
        Expr::Concat(l, r) => default_expr_is_constant(l) && default_expr_is_constant(r),
        Expr::Row(items) => items.iter().all(default_expr_is_constant),
        _ => false,
    }
}

pub(crate) fn alter_set_default(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col: &str,
    default: Option<DefaultExpr>,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?;
    let ci = t.column_index(col).ok_or_else(|| {
        exec_err(
            "42703",
            format!("column \"{}\" of relation \"{}\" does not exist", col, name),
        )
    })?;
    // v2.56: PG19 ATExecColumnDefault — a generated column has no
    // default to set or drop (0A000).
    if t.gen_cols.get(ci).is_some_and(|g| g.is_some()) {
        return Err(exec_err(
            "0A000",
            format!(
                "column \"{}\" of relation \"{}\" is a generated column",
                col, name
            ),
        ));
    }
    // v2.28: PG19 ATExecSetDefault — an identity column's default is
    // its sequence; SET DEFAULT is rejected (55000).
    if default.is_some() && t.identity_at(ci) != 0 {
        return Err(exec_err(
            "55000",
            format!(
                "column \"{}\" of relation \"{}\" is an identity column",
                col, name
            ),
        ));
    }
    if let Some(DefaultExpr::Expr(e)) = &default {
        validate_constraint_expr(e, "DEFAULT").map_err(sql_err)?;
        // v1.96: a NEW default expression needs USAGE on the types
        // it names in casts (PG19: new stored expressions require
        // USAGE; rebuilds of existing expressions do not).
        check_expr_cast_usages(eng, ctx, e)?;
    }
    let mut next = t.clone();
    // v2.54: PG19 cookDefault validates a CONSTANT default against
    // the column type at ALTER time — `SET DEFAULT 'wrong_datatype'`
    // on an integer column is an error here, not at first INSERT.
    // Non-constant expressions keep the lazy behavior. (Runs after
    // the clone so `t`'s borrow of eng.db is released.)
    if let Some(d) = &default {
        let col_ty = next.columns[ci].1.clone();
        let cname = next.columns[ci].0.clone();
        match d {
            DefaultExpr::Lit(lit) => {
                coerce_literal(lit, &col_ty, &cname)?;
            }
            DefaultExpr::Expr(e) if default_expr_is_constant(e) => {
                eval_default(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    &ctx.role,
                    d,
                    &col_ty,
                    &cname,
                )?;
            }
            _ => {}
        }
    }
    next.defaults[ci] = default;
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v1.97: all tables that inherit from (or are partitions of)
/// `name`, transitively — PG19 renameatt recurses to every
/// inheritor. Names are catalog keys of permanent tables.
/// v1.97: all partition descendants (recursive partition
/// children, not inheritance children) of a table.
pub(crate) fn partition_descendants(eng: &Engine, ctx: &StmtCtx, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut stack: Vec<String> = vec![name.to_string()];
    while let Some(cur) = stack.pop() {
        if let Some(t) = eng
            .db
            .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
        {
            if let Some(p) = &t.partition {
                for c in &p.children {
                    if !out.contains(c) {
                        out.push(c.clone());
                        stack.push(c.clone());
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn rename_descendants(eng: &Engine, ctx: &StmtCtx, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut frontier: Vec<String> = vec![name.to_string()];
    while let Some(cur) = frontier.pop() {
        let keys: Vec<String> = eng.db.tables.keys().cloned().collect();
        for k in keys {
            if k == name || out.contains(&k) {
                continue;
            }
            let is_child = eng
                .db
                .find_table(&k, ctx.snap, &ctx.all_xids, ctx.session)
                .is_some_and(|t| {
                    t.inherits.iter().any(|p| p == &cur)
                        || t.partition.as_ref().and_then(|p| p.parent.as_deref())
                            == Some(cur.as_str())
                });
            if is_child {
                out.push(k.clone());
                frontier.push(k);
            }
        }
    }
    out
}

/// Whether any ancestor (inherits / partition parent, transitively)
/// of table `t0` has a column named `col`.
fn ancestor_has_column(eng: &Engine, ctx: &StmtCtx, t0: &Table, col: &str) -> bool {
    let mut stack: Vec<String> = t0.inherits.clone();
    if let Some(p) = t0.partition.as_ref().and_then(|p| p.parent.clone()) {
        stack.push(p);
    }
    let mut seen: Vec<String> = Vec::new();
    while let Some(p) = stack.pop() {
        if seen.contains(&p) {
            continue;
        }
        seen.push(p.clone());
        if let Some(pt) = eng.db.find_table(&p, ctx.snap, &ctx.all_xids, ctx.session) {
            if pt.columns.iter().any(|(cn, _)| cn == col) {
                return true;
            }
            stack.extend(pt.inherits.iter().cloned());
            if let Some(pp) = pt.partition.as_ref().and_then(|x| x.parent.clone()) {
                stack.push(pp);
            }
        }
    }
    false
}

/// v1.97: rename a column in ONE table (no guards, no recursion):
/// dependent views are rewritten first (their stored query text
/// follows the new name, PG19 ruleutils semantics), then the
/// table's own checks/defaults/unique/pkey/fk lists, other tables'
/// FK reference lists, and index column names follow.
pub(crate) fn rename_column_one_table(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    old: &str,
    new: &str,
) -> Result<(), ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    let is_temp = eng.db.is_temp_table(ctx.session, name);
    // v1.97: dependent views/matviews follow the rename by having
    // their stored query text rewritten (was: blanket 2BP01 refusal
    // since v0.77). Temp tables have no global views (v0.77 note).
    if !is_temp {
        rewrite_views_for_rename(eng, ctx, name, old, new)?;
    }
    let mut next = t;
    let ci = next.column_index(old).expect("checked by caller");
    next.columns[ci].0 = new.to_string();
    // Rename inside CHECK/DEFAULT expressions.
    for c in &mut next.checks {
        rename_col_in_expr(&mut c.expr, old, new);
    }
    for d in &mut next.defaults {
        if let Some(DefaultExpr::Expr(e)) = d {
            rename_col_in_expr(e, old, new);
        }
    }
    // Rename inside unique/pkey/fk column lists.
    for u in &mut next.uniques {
        for c in &mut u.cols {
            if c == old {
                *c = new.to_string();
            }
        }
    }
    if let Some(pk) = &mut next.pkey {
        for c in &mut pk.cols {
            if c == old {
                *c = new.to_string();
            }
        }
    }
    for fk in &mut next.fks {
        for c in &mut fk.cols {
            if c == old {
                *c = new.to_string();
            }
        }
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    if !is_temp {
        // Other tables' FKs that REFERENCE this column follow too
        // (PG19 renameatt updates the constraint's referenced side).
        let referrers: Vec<String> = eng
            .db
            .tables
            .keys()
            .filter(|k| k.as_str() != name)
            .cloned()
            .collect();
        for rname in referrers {
            let needs = eng
                .db
                .find_table(&rname, ctx.snap, &ctx.all_xids, ctx.session)
                .is_some_and(|ot| {
                    ot.fks
                        .iter()
                        .any(|fk| fk.ref_table == name && fk.ref_cols.iter().any(|c| c == old))
                });
            if !needs {
                continue;
            }
            let mut ot = eng
                .db
                .find_table(&rname, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("checked")
                .clone();
            for fk in &mut ot.fks {
                if fk.ref_table == name {
                    for c in &mut fk.ref_cols {
                        if c == old {
                            *c = new.to_string();
                        }
                    }
                }
            }
            alter_swap(eng, ctx, &rname, None, ot, None)?;
        }
        // Update index col_names. v0.77: temp tables have no global
        // indexes — skipped above via is_temp.
        let ix_names: Vec<String> = eng
            .db
            .indexes
            .iter()
            .filter(|(_, ix)| ix.def.table == name)
            .map(|(n, _)| n.clone())
            .collect();
        for ix_name in ix_names {
            if let Some(ix) = eng.db.indexes.get_mut(&ix_name) {
                for c in &mut ix.def.col_names {
                    if c == old {
                        *c = new.to_string();
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn alter_rename_column_ext(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    old: &str,
    new: &str,
    only: bool,
    top: bool,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    // v1.96 finishing pass: PG19 forbids this on typed tables
    // (the column set is owned by the OF type).
    if eng.db.typed_tables.contains_key(name) {
        return Err(exec_err(
            "42P16",
            "cannot rename column of typed table".to_string(),
        ));
    }
    if t.column_index(old).is_none() {
        return Err(exec_err(
            "42703",
            format!("column \"{}\" of relation \"{}\" does not exist", old, name),
        ));
    }
    // v2.44: PG19 RenameColumn — the new name must not collide
    // with a system column name (42701).
    if matches!(
        new,
        "oid" | "tableoid" | "xmin" | "cmin" | "xmax" | "cmax" | "ctid"
    ) {
        return Err(exec_err(
            "42701",
            format!(
                "column name \"{}\" conflicts with a system column name",
                new
            ),
        ));
    }
    if t.column_index(new).is_some() {
        return Err(exec_err(
            "42701",
            format!("column \"{}\" of relation \"{}\" already exists", new, name),
        ));
    }
    if top {
        // v1.97: PG19 renameatt_internal guards. ONLY with any
        // inheritance children fails first (the recurse=false
        // branch); a non-ONLY rename of a column the table itself
        // inherited fails as an inherited-column rename.
        let descendants = rename_descendants(eng, ctx, name);
        if only && !descendants.is_empty() {
            return Err(exec_err(
                "42P16",
                format!(
                    "inherited column \"{}\" must be renamed in child tables too",
                    old
                ),
            ));
        }
        if ancestor_has_column(eng, ctx, &t, old) {
            return Err(exec_err(
                "42P16",
                format!("cannot rename inherited column \"{}\"", old),
            ));
        }
        // v2.43 (PG19 renameatt_internal): the attinhcount >
        // numparents guard — a descendant whose column also
        // arrives from OUTSIDE this hierarchy blocks the rename
        // (inherit.sql inht1/inhs1/inhts: b arrives via both
        // parents), while a pure diamond inside the hierarchy
        // (inht2/inht3/inht4) renames cleanly.
        if !only && inherited_column_blocker(eng, ctx, name, old).is_some() {
            return Err(exec_err(
                "42P16",
                format!("cannot rename inherited column \"{}\"", old),
            ));
        }
        rename_column_one_table(eng, ctx, name, old, new)?;
        if !only {
            for child in descendants {
                // A descendant reached through several paths may
                // already carry the new name; skip those without
                // the old column.
                let has_old = eng
                    .db
                    .find_table(&child, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|ct| ct.column_index(old).is_some());
                if has_old {
                    rename_column_one_table(eng, ctx, &child, old, new)?;
                }
            }
        }
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    rename_column_one_table(eng, ctx, name, old, new)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

pub(crate) fn alter_rename_to(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    new_name: &str,
) -> Result<ExecResult, ExecError> {
    // v2.55 finisher: PG scopes the target-exists check to the
    // SOURCE relation's own schema — renaming public a1 TO tt1 must
    // not be blocked by temp_view_test.tt1 (create_view.sql). The
    // old check resolved new_name through find_table's suffix
    // fallback, which crosses schemas.
    {
        // The target schema: the qualifier when the new name is
        // dotted (the SET SCHEMA path renames alter1.t1 ->
        // alter2.t1 through here), else the source's own schema.
        let target_schema = match new_name.rsplit_once('.') {
            Some((sch, _)) => sch.to_string(),
            None => match (
                eng.db.resolve_table_key(name, ctx.snap, &ctx.all_xids),
                eng.db.resolve_view_key(name, ctx.snap, ctx.own),
            ) {
                (Some(k), _) | (_, Some(k)) => schema_of_key(eng, &k),
                _ => create_schema_of(eng, ctx, name),
            },
        };
        let new_leaf = new_name.rsplit('.').next().unwrap_or(new_name);
        if relation_exists_in_schema(eng, ctx, &target_schema, new_leaf) {
            return Err(exec_err(
                "42P07",
                format!("relation \"{}\" already exists", new_name),
            ));
        }
    }
    let t = match eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    {
        Some(t) => t,
        None => {
            // v2.16: ALTER TABLE also addresses views and indexes
            // in PG19 (RenameRelation works on any relation kind).
            if let Some(v) = eng.db.find_view(name, ctx.snap, ctx.own).cloned() {
                let mut def = v;
                // v2.55 finisher: the renamed view keeps its schema —
                // store under the canonical key for (source schema,
                // new leaf), not the bare written spelling.
                let src_key = eng
                    .db
                    .resolve_view_key(name, ctx.snap, ctx.own)
                    .unwrap_or_else(|| name.to_string());
                let src_schema = schema_of_key(eng, &src_key);
                let new_leaf = new_name.rsplit('.').next().unwrap_or(new_name);
                let new_key = if new_name.contains('.') {
                    new_name.to_string()
                } else if src_schema == "public" {
                    new_leaf.to_string()
                } else {
                    format!("{}.{}", src_schema, new_leaf)
                };
                drop_view_internal(eng, ctx, name)?;
                def.created_xmin = ctx.write_xid;
                def.dropped_xmax = 0;
                eng.db.views.entry(new_key.clone()).or_default().push(def);
                note_obj_schema(eng, ctx, &new_key, &new_key);
                ctx.writes.push(WriteOp::CreateView { name: new_key });
                // Dependent views' deps lists follow the rename
                // (the same treatment table renames get above).
                let view_names: Vec<String> = eng.db.views.keys().cloned().collect();
                for vname in view_names {
                    if let Some(vs) = eng.db.views.get_mut(&vname) {
                        for v in vs.iter_mut() {
                            for d in &mut v.deps {
                                if d == name {
                                    *d = new_name.to_string();
                                }
                            }
                        }
                    }
                }
                return Ok(ExecResult::Command {
                    tag: "ALTER TABLE".to_string(),
                });
            }
            if eng.db.find_index(name, ctx.snap, &ctx.all_xids).is_some()
                || eng
                    .db
                    .temp_indexes
                    .get(&ctx.session)
                    .is_some_and(|m| m.contains_key(name))
            {
                exec_alter_index(
                    eng,
                    ctx,
                    name,
                    false,
                    &crate::sql::AlterIndexAction::RenameTo {
                        new_name: new_name.to_string(),
                    },
                )?;
                return Ok(ExecResult::Command {
                    tag: "ALTER TABLE".to_string(),
                });
            }
            return Err(exec_err(
                "42P01",
                format!("relation \"{}\" does not exist", name),
            ));
        }
    };
    // v0.77: a temp-table rename is session-local — never rewrite other
    // tables' FKs, view deps, or global indexes, which belong to the
    // permanent catalog (a shadowed same-named permanent table's
    // objects must not be touched).
    let is_temp = eng.db.is_temp_table(ctx.session, name);
    // Update FK ref_table in other tables that point at the old name.
    if !is_temp {
        let mut ref_tables: Vec<String> = Vec::new();
        for (tname, vs) in &eng.db.tables {
            if tname == name {
                continue;
            }
            if let Some(ot) = vs
                .iter()
                .find(|tt| crate::storage::table_visible(tt, ctx.snap, &ctx.all_xids))
            {
                if ot.fks.iter().any(|fk| fk.ref_table == name) {
                    ref_tables.push(tname.clone());
                }
            }
        }
        for tname in ref_tables {
            let ot = eng
                .db
                .find_table(&tname, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("found above")
                .clone();
            let mut onext = ot.clone();
            for fk in &mut onext.fks {
                if fk.ref_table == name {
                    fk.ref_table = new_name.to_string();
                }
            }
            alter_swap(eng, ctx, &tname, None, onext, None)?;
        }
        // Update view dependencies.
        let mut view_names: Vec<String> = Vec::new();
        for (vname, vs) in &eng.db.views {
            if vs.iter().any(|v| {
                crate::storage::view_visible(v, ctx.snap, ctx.own)
                    && v.deps.iter().any(|d| d == name)
            }) {
                view_names.push(vname.clone());
            }
        }
        for vname in view_names {
            if let Some(vs) = eng.db.views.get_mut(&vname) {
                if let Some(v) = vs
                    .iter_mut()
                    .find(|v| crate::storage::view_visible(v, ctx.snap, ctx.own))
                {
                    for d in &mut v.deps {
                        if d == name {
                            *d = new_name.to_string();
                        }
                    }
                }
            }
        }
    }
    // v2.70 (D1): partition links follow a rename too — a renamed
    // partition child must replace its entry in the parent's
    // children list, and a renamed partitioned parent must update
    // every child's parent link (likewise plain INHERITS links).
    // Without this, DROP TABLE on the parent later resolves the
    // child by its pre-rename name (42P01 "table \"part_attmp1\"
    // does not exist" after ALTER TABLE part_attmp1 RENAME TO
    // part_at2tmp1).
    if !is_temp {
        let keys: Vec<String> = eng.db.tables.keys().cloned().collect();
        for k in keys {
            if k == name {
                continue;
            }
            let Some(ot) = eng
                .db
                .find_table(&k, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned()
            else {
                continue;
            };
            let mut onext = ot.clone();
            let mut changed = false;
            if let Some(p) = &mut onext.partition {
                for c in &mut p.children {
                    if c == name {
                        *c = new_name.to_string();
                        changed = true;
                    }
                }
                if p.parent.as_deref() == Some(name) {
                    p.parent = Some(new_name.to_string());
                    changed = true;
                }
            }
            for inh in &mut onext.inherits {
                if inh == name {
                    *inh = new_name.to_string();
                    changed = true;
                }
            }
            if changed {
                alter_swap(eng, ctx, &k, None, onext, None)?;
            }
        }
    }
    alter_swap(eng, ctx, name, Some(new_name.to_string()), t, None)?;
    // Indexes were updated inside alter_swap; fix their table field via def.
    // v0.77: temp tables have no global indexes — skip.
    if !is_temp {
        for ix in eng.db.indexes.values_mut() {
            if ix.def.table == name {
                ix.def.table = new_name.to_string();
            }
        }
        // v2.55 finisher: index map KEYS are schema-qualified by
        // the owning table (index_storage_key) — a rename / SET
        // SCHEMA that changes the table's key prefix must re-key
        // its indexes, or key-computing paths (DROP TABLE's
        // index_storage_key drop, DROP SCHEMA CASCADE) miss them
        // ("index alter2.t1_pkey does not exist" after
        // alter1.t1 SET SCHEMA alter2).
        let stale: Vec<String> = eng
            .db
            .indexes
            .iter()
            .filter(|(_, ix)| ix.def.table == new_name)
            .filter(|(k, ix)| **k != eng.db.index_storage_key(&ix.def.table, &ix.def.name))
            .map(|(k, _)| k.clone())
            .collect();
        for old_key in stale {
            if let Some(ix) = eng.db.indexes.remove(&old_key) {
                let new_key = eng.db.index_storage_key(&ix.def.table, &ix.def.name);
                eng.db.indexes.insert(new_key, ix);
            }
        }
    }
    // v2.71: stored reloptions follow the rename (best-effort:
    // the old entry may be keyed by the written name or the
    // resolved storage key; the new entry lands under the new
    // table's resolved key and its written form).
    {
        let old_keys: Vec<String> = eng
            .db
            .rel_reloptions
            .keys()
            .filter(|k| {
                k.as_str() == name
                    || k.rsplit('.').next().unwrap_or(k.as_str())
                        == name.rsplit('.').next().unwrap_or(name)
            })
            .cloned()
            .collect();
        for old_key in old_keys {
            if let Some(opts) = eng.db.rel_reloptions.remove(&old_key) {
                let new_key = eng
                    .db
                    .resolve_table_key(new_name, ctx.snap, &ctx.all_xids)
                    .unwrap_or_else(|| new_name.to_string());
                eng.db.rel_reloptions.insert(new_key, opts.clone());
                eng.db.rel_reloptions.insert(new_name.to_string(), opts);
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

// ---------------------------------------------------------------------------
// v2.16: RENAME CONSTRAINT / SET SCHEMA / index rename helpers
// ---------------------------------------------------------------------------

/// v2.16: rename an index in the registry (global or session temp),
/// logging the Drop+Create WriteOp pair so undo and WAL replay see
/// the same shape the DROP COLUMN rebuild uses. The caller has
/// already validated existence.
pub(crate) fn rename_index_internal(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    old: &str,
    new: &str,
) -> Result<(), ExecError> {
    // Session temp index first (temp tables own session-local indexes).
    let temp_hit = eng
        .db
        .temp_indexes
        .get(&ctx.session)
        .and_then(|m| m.get(old))
        .cloned();
    if let Some(ix) = temp_hit {
        if let Some(m) = eng.db.temp_indexes.get_mut(&ctx.session) {
            m.remove(old);
        }
        ctx.writes.push(WriteOp::DropTempIndex {
            session: ctx.session,
            name: old.to_string(),
            index: ix.clone(),
        });
        let mut nix = ix;
        nix.def.name = new.to_string();
        nix.def.created_xmin = ctx.own;
        nix.def.dropped_xmax = 0;
        eng.db
            .temp_indexes
            .entry(ctx.session)
            .or_default()
            .insert(new.to_string(), nix);
        ctx.writes.push(WriteOp::CreateTempIndex {
            session: ctx.session,
            name: new.to_string(),
        });
        return Ok(());
    }
    let ix = eng
        .db
        .find_index(old, ctx.snap, &ctx.all_xids)
        .ok_or_else(|| exec_err("42P01", format!("index \"{}\" does not exist", old)))?
        .clone();
    eng.db
        .find_index_mut(old, ctx.snap, &ctx.all_xids)
        .expect("index still present")
        .def
        .dropped_xmax = ctx.own;
    // v2.55: write ops and the map insertion use storage keys;
    // the renamed index keeps its table's schema.
    let old_key = eng.db.index_storage_key(&ix.def.table, &ix.def.name);
    ctx.writes.push(WriteOp::DropIndex {
        name: old_key,
        index: ix.clone(),
    });
    let mut nix = ix;
    nix.def.name = new.rsplit('.').next().unwrap_or(new).to_string();
    nix.def.created_xmin = ctx.own;
    nix.def.dropped_xmax = 0;
    let new_key = eng.db.index_storage_key(&nix.def.table, &nix.def.name);
    eng.db.indexes.insert(new_key.clone(), nix);
    ctx.writes.push(WriteOp::CreateIndex { name: new_key });
    Ok(())
}

/// v2.16: `ALTER TABLE t RENAME CONSTRAINT old TO new` (PG19
/// RenameConstraint). Renames the constraint in whichever catalog
/// list carries it (checks incl. NOT NULL checks, uniques, pkey,
/// FKs) and renames a same-named backing index with it (PG keeps
/// constraint and backing index names in lockstep). A missing
/// constraint is 42704; a name already taken on the table is 42710.
/// Does table `t` carry a constraint whose definition matches the
/// one named `old` on `src` (same kind, same payload)? Used to tell
/// an inherited copy from an independent same-named constraint.
fn constraint_def_matches(src: &Table, t: &Table, old: &str) -> bool {
    if let Some(c) = src.checks.iter().find(|c| &c.name == old) {
        return t.checks.iter().any(|x| &x.name == old && x.expr == c.expr);
    }
    if let Some(u) = src.uniques.iter().find(|u| &u.name == old) {
        return t.uniques.iter().any(|x| &x.name == old && x.cols == u.cols);
    }
    if src.pkey.as_ref().is_some_and(|p| &p.name == old) {
        return t.pkey.as_ref().is_some_and(|p| &p.name == old);
    }
    if let Some(f) = src.fks.iter().find(|f| &f.name == old) {
        return t
            .fks
            .iter()
            .any(|x| &x.name == old && x.ref_table == f.ref_table && x.cols == f.cols);
    }
    false
}

/// All transitive inheritance ancestors of `table`.
fn inheritance_ancestors(db: &Database, table: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut stack: Vec<String> = db
        .tables
        .get(table)
        .and_then(|vs| vs.last())
        .map(|t| t.inherits.clone())
        .unwrap_or_default();
    while let Some(p) = stack.pop() {
        if out.contains(&p) {
            continue;
        }
        if let Some(pt) = db.tables.get(&p).and_then(|vs| vs.last()) {
            stack.extend(pt.inherits.iter().cloned());
        }
        out.push(p);
    }
    out
}

/// All transitive inheritance descendants of `table`.
fn inheritance_descendants(db: &Database, table: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut frontier: Vec<String> = vec![table.to_string()];
    while let Some(cur) = frontier.pop() {
        for (k, vs) in db.tables.iter() {
            if vs
                .last()
                .is_some_and(|t| t.inherits.iter().any(|p| p == &cur))
                && !out.contains(k)
                && k != table
            {
                out.push(k.clone());
                frontier.push(k.clone());
            }
        }
    }
    out
}

pub(crate) fn alter_rename_constraint(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    old: &str,
    new: &str,
    only: bool,
) -> Result<ExecResult, ExecError> {
    // PG19 RenameConstraint locality rules (42P16): a constraint
    // that exists on this table only as an inherited copy cannot be
    // renamed here; with ONLY, a constraint that also lives on
    // inheritance children cannot be renamed on the parent alone.
    {
        let t_owned = eng
            .db
            .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
            .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
            .clone();
        if table_has_constraint(&t_owned, old) {
            for anc in inheritance_ancestors(&eng.db, name) {
                if let Some(at) = eng.db.tables.get(&anc).and_then(|vs| vs.last()) {
                    if table_has_constraint(at, old) && constraint_def_matches(at, &t_owned, old) {
                        return Err(exec_err(
                            "42P16",
                            format!("cannot rename inherited constraint \"{}\"", old),
                        ));
                    }
                }
            }
            if only {
                for desc in inheritance_descendants(&eng.db, name) {
                    if let Some(dt) = eng.db.tables.get(&desc).and_then(|vs| vs.last()) {
                        if table_has_constraint(dt, old)
                            && constraint_def_matches(&t_owned, dt, old)
                        {
                            return Err(exec_err(
                                "42P16",
                                format!(
                                    "inherited constraint \"{}\" must be renamed in child tables too",
                                    old
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    if !table_has_constraint(&t, old) {
        return Err(exec_err(
            "42704",
            format!(
                "constraint \"{}\" for relation \"{}\" does not exist",
                old, name
            ),
        ));
    }
    if old != new && table_has_constraint(&t, new) {
        return Err(exec_err(
            "42710",
            format!(
                "constraint \"{}\" for relation \"{}\" already exists",
                new, name
            ),
        ));
    }
    let mut next = t.clone();
    for c in next.checks.iter_mut() {
        if c.name == old {
            c.name = new.to_string();
        }
    }
    for u in next.uniques.iter_mut() {
        if u.name == old {
            u.name = new.to_string();
        }
    }
    if let Some(p) = next.pkey.as_mut() {
        if p.name == old {
            p.name = new.to_string();
        }
    }
    for f in next.fks.iter_mut() {
        if f.name == old {
            f.name = new.to_string();
        }
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    // Backing-index lockstep rename (unique / pkey indexes only:
    // their index name equals the constraint name in this engine).
    let backed =
        t.uniques.iter().any(|u| u.name == old) || t.pkey.as_ref().is_some_and(|p| p.name == old);
    if backed && old != new {
        let has_ix = eng.db.find_index(old, ctx.snap, &ctx.all_xids).is_some()
            || eng
                .db
                .temp_indexes
                .get(&ctx.session)
                .is_some_and(|m| m.contains_key(old));
        if has_ix {
            rename_index_internal(eng, ctx, old, new)?;
        }
    }
    // v2.16: inheritance descendants carry their own copies of the
    // constraint (PG19 renames the constraint on the whole tree;
    // exec_alter's own recursion does not carry this action).
    if old != new {
        for child in inheritance_descendants(&eng.db, name) {
            let Some(ct) = eng
                .db
                .find_table(&child, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned()
            else {
                continue;
            };
            if !table_has_constraint(&ct, old) {
                continue;
            }
            let child_backed = ct.uniques.iter().any(|u| u.name == old)
                || ct.pkey.as_ref().is_some_and(|p| p.name == old);
            let mut cnext = ct;
            for c in cnext.checks.iter_mut() {
                if c.name == old {
                    c.name = new.to_string();
                }
            }
            for u in cnext.uniques.iter_mut() {
                if u.name == old {
                    u.name = new.to_string();
                }
            }
            if let Some(p) = cnext.pkey.as_mut() {
                if p.name == old {
                    p.name = new.to_string();
                }
            }
            for f in cnext.fks.iter_mut() {
                if f.name == old {
                    f.name = new.to_string();
                }
            }
            alter_swap(eng, ctx, &child, None, cnext, None)?;
            if child_backed {
                let ix_here = eng
                    .db
                    .find_index(old, ctx.snap, &ctx.all_xids)
                    .is_some_and(|ix| ix.def.table == child);
                if ix_here {
                    rename_index_internal(eng, ctx, old, new)?;
                }
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.16: `COMMENT ON <object> ... IS ...` for the general object
/// family (PG19 CommentStmt). The comment text is not stored
/// (pg_description is not materialized — the v2.14 CommentOnTrigger
/// precedent); the object is validated against the catalogs the
/// engine models, with PG's error codes, and object kinds with no
/// catalog here (collations, conversions, text search, event
/// triggers, rules, statistics, large objects, subscriptions,
/// foreign wrappers/servers) are accepted as catalog no-ops.
/// v2.54: write (or, for None, remove) one pg_description text in
/// the in-memory store (see Database::obj_comments for the key
/// discipline). Shared by exec_comment_on and the dedicated
/// COMMENT ON CONSTRAINT dispatch arm.
pub(crate) fn set_obj_comment(db: &mut Database, key: String, comment: Option<&str>) {
    match comment {
        // v2.62: PG19 CommentObject: an empty-string comment is
        // stored as NO comment (obj_description reads NULL).
        Some(c) if !c.is_empty() => {
            db.obj_comments.insert(key, c.to_string());
        }
        _ => {
            db.obj_comments.remove(&key);
        }
    }
}

pub(crate) fn exec_comment_on(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    target: &str,
    name: &str,
    sub: Option<&str>,
    // The comment text itself: validated by the parser; stored
    // only for the families that read it back (database, and
    // v2.36 the FDW registries via obj_description).
    _comment: Option<&str>,
) -> Result<ExecResult, ExecError> {
    let rel_missing = || exec_err("42P01", format!("relation \"{}\" does not exist", name));
    match target {
        "table" | "foreign_table" => {
            if eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .is_none()
                && eng.db.find_view(name, ctx.snap, ctx.own).is_none()
            {
                return Err(rel_missing());
            }
            // v2.36: foreign-table comments are stored on the FDW
            // metadata (read back via obj_description on pg_class).
            if target == "foreign_table" {
                if let Some(mk) = foreign_meta_key(&eng.db, name) {
                    if let Some(meta) = eng.db.foreign_tables.get_mut(&mk) {
                        meta.comment = _comment.map(|c| c.to_string());
                    }
                }
            }
            // v2.54: plain-table comments are stored by relation
            // OID (read back via obj_description(oid, 'pg_class')).
            if target == "table" {
                if let Some(t) = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                {
                    let oid = t.oid;
                    set_obj_comment(&mut eng.db, format!("rel:{}", oid), _comment);
                }
            }
        }
        "view" => {
            if eng.db.find_view(name, ctx.snap, ctx.own).is_none()
                && eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_none()
            {
                return Err(rel_missing());
            }
        }
        "index" => {
            if eng.db.find_index(name, ctx.snap, &ctx.all_xids).is_none()
                && !eng
                    .db
                    .temp_indexes
                    .get(&ctx.session)
                    .is_some_and(|m| m.contains_key(name))
            {
                return Err(rel_missing());
            }
            // v2.54: store by the index's pg_class OID (the shared
            // synthetic index_oid_map, so obj_description agrees).
            let oids = crate::exec::catalog::index_oid_map(&eng.db, ctx.snap, ctx.own, ctx.session);
            if let Some(oid) = oids.get(name) {
                set_obj_comment(&mut eng.db, format!("rel:{}", oid), _comment);
            }
        }
        "column" => {
            let t = eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(rel_missing)?;
            let col = sub.unwrap_or_default();
            // A composite TYPE's fields are also commentable via
            // COMMENT ON COLUMN type.field in PG; table columns are
            // the modeled case, type fields fall through below.
            if !t.columns.iter().any(|(cn, _)| cn == col) {
                let type_fields_ok = eng
                    .db
                    .types
                    .get(name)
                    .and_then(|st| st.composite.as_ref())
                    .is_some_and(|fields| fields.iter().any(|(f, _, _)| f == col));
                if !type_fields_ok {
                    return Err(exec_err(
                        "42703",
                        format!("column \"{}\" of relation \"{}\" does not exist", col, name),
                    ));
                }
            }
            // v2.54: store by (relation OID, attnum) — the
            // col_description key. Composite-type fields have no
            // relation OID and stay unstored.
            if let Some(i) = t.column_index(col) {
                let attnum = t.attnums.get(i).copied().unwrap_or(i as i16 + 1);
                let key = format!("col:{}:{}", t.oid, attnum);
                set_obj_comment(&mut eng.db, key, _comment);
            }
        }
        "sequence" => {
            if eng.db.find_sequence(name, ctx.snap, ctx.own).is_none() {
                return Err(rel_missing());
            }
        }
        "type" => {
            let known = eng.db.types.contains_key(name)
                || eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some()
                || crate::sql::coltype_by_name(name).is_ok();
            if !known {
                return Err(exec_err(
                    "42704",
                    format!("type \"{}\" does not exist", name),
                ));
            }
        }
        "domain" => {
            let is_domain = eng.db.find_type(name).is_some_and(|st| st.domain.is_some());
            if !is_domain {
                return Err(exec_err(
                    "42704",
                    format!("type \"{}\" does not exist", name),
                ));
            }
        }
        "constraint" => {
            // COMMENT ON CONSTRAINT name ON DOMAIN dom: validate
            // the domain and the named check on it.
            let dom_name = sub.unwrap_or_default();
            let dom = eng.db.find_type(dom_name).and_then(|st| st.domain.as_ref());
            let Some(dom) = dom else {
                return Err(exec_err(
                    "42704",
                    format!("type \"{}\" does not exist", dom_name),
                ));
            };
            if !dom.checks.iter().any(|c| &c.name == name) {
                return Err(exec_err(
                    "42704",
                    format!(
                        "constraint \"{}\" for domain \"{}\" does not exist",
                        name, dom_name
                    ),
                ));
            }
        }
        "function" | "procedure" => {
            let known = eng.db.functions.contains_key(name)
                || eng
                    .db
                    .functions
                    .keys()
                    .any(|k| k.rsplit('.').next() == Some(name));
            if !known {
                return Err(exec_err(
                    "42883",
                    format!("function \"{}\" does not exist", name),
                ));
            }
            // v2.45: store the comment on the matching overloads
            // (read back via obj_description(oid, 'pg_proc')).
            let base = name.rsplit('.').next().unwrap_or(name);
            for (k, defs) in eng.db.functions.iter_mut() {
                if k == name || k.rsplit('.').next() == Some(base) {
                    for d in defs.iter_mut() {
                        d.comment = _comment.map(|c| c.to_string());
                    }
                }
            }
        }
        "aggregate" => {
            let known = eng.db.aggregates.contains_key(name)
                || eng
                    .db
                    .aggregates
                    .keys()
                    .any(|k| k.rsplit('.').next() == Some(name));
            if !known {
                return Err(exec_err(
                    "42883",
                    format!("aggregate \"{}\" does not exist", name),
                ));
            }
        }
        "role" => {
            if eng.db.find_role(name, ctx.snap, ctx.own).is_none() {
                return Err(exec_err(
                    "42704",
                    format!("role \"{}\" does not exist", name),
                ));
            }
            // v2.16: PG19 comment.c — commenting on a role requires
            // superuser, being the role itself, or holding the ADMIN
            // option on it (creators get that implicitly at CREATE
            // ROLE); otherwise 42501.
            let is_super = crate::storage::is_superuser_snap(&eng.db, ctx.role, ctx.snap, ctx.own);
            if !is_super && ctx.role != name {
                let has_admin = eng
                    .db
                    .find_role(ctx.role, ctx.snap, ctx.own)
                    .is_some_and(|r| r.memberships.iter().any(|m| m.role == name && m.admin));
                if !has_admin {
                    return Err(exec_err("42501", "permission denied".to_string()));
                }
            }
        }
        "schema" => {
            if !eng.db.schemas.iter().any(|s| s == name) {
                return Err(exec_err(
                    "3F000",
                    format!("schema \"{}\" does not exist", name),
                ));
            }
        }
        // v2.17: COMMENT ON STATISTICS checks the modeled registry.
        "statistics" => {
            let (sch, nm) = extstats::split_qname(name);
            let found = eng
                .db
                .ext_stats
                .iter()
                .find(|o| o.name == nm && sch.as_ref().is_none_or(|s| &o.schema == s));
            let Some(obj) = found else {
                return Err(exec_err(
                    "42P01",
                    format!("statistics object \"{}\" does not exist", nm),
                ));
            };
            // v2.30: PG19 comment.c requires ownership of the
            // statistics object (42501), like DROP STATISTICS.
            if obj.owner != ctx.role
                && !crate::storage::is_superuser_snap(&eng.db, ctx.role, ctx.snap, ctx.own)
            {
                return Err(exec_err(
                    "42501",
                    format!("must be owner of statistics object {}", obj.name),
                ));
            }
        }
        // v2.19: COMMENT ON RULE validates against the rule
        // registry (plus the synthesized _RETURN of a view).
        "rule" => {
            let rel = sub.unwrap_or_default();
            let key = crate::exec::rules::rule_rel_key(rel);
            let is_view = eng.db.find_view(rel, ctx.snap, ctx.own).is_some()
                || eng.db.views.contains_key(&key);
            let found =
                crate::exec::rules::rules_on(eng, &crate::exec::rules::rule_key_for(eng, ctx, rel))
                    .iter()
                    .any(|r| r.name == name)
                    || (name.eq_ignore_ascii_case("_RETURN") && is_view);
            if !found {
                return Err(exec_err(
                    "42704",
                    format!("rule \"{}\" for relation \"{}\" does not exist", name, key),
                ));
            }
        }
        // v2.34: COMMENT ON DATABASE stores the text — it is the
        // one comment the pg_stat family reads back
        // (shobj_description(oid, 'pg_database')). The hosted
        // database is "postgres"; other names are 42704 like PG.
        // (In-memory only, like the stats registries: a rolled-back
        // COMMENT leaks, a documented divergence.)
        "database" => {
            if name != "postgres" {
                return Err(exec_err(
                    "42704",
                    format!("database \"{}\" does not exist", name),
                ));
            }
            eng.db.db_comment = _comment.map(|c| c.to_string());
        }
        // v2.36: COMMENT ON FOREIGN DATA WRAPPER / SERVER validate
        // against the registries (comments are validated, not
        // stored, like the rest of this family).
        "foreign_data_wrapper" => {
            let Some(pos) = eng.db.fdws.iter().position(|f| f.name == name) else {
                return Err(exec_err(
                    "42704",
                    format!("foreign-data wrapper \"{}\" does not exist", name),
                ));
            };
            if !owns(eng, ctx, ctx.role, &eng.db.fdws[pos].owner.clone()) {
                return Err(exec_err(
                    "42501",
                    format!("must be owner of foreign-data wrapper {}", name),
                ));
            }
            eng.db.fdws[pos].comment = _comment.map(|c| c.to_string());
        }
        "server" => {
            let Some(pos) = eng.db.foreign_servers.iter().position(|s| s.name == name) else {
                return Err(exec_err(
                    "42704",
                    format!("server \"{}\" does not exist", name),
                ));
            };
            if !owns(
                eng,
                ctx,
                ctx.role,
                &eng.db.foreign_servers[pos].owner.clone(),
            ) {
                return Err(exec_err(
                    "42501",
                    format!("must be owner of foreign server {}", name),
                ));
            }
            eng.db.foreign_servers[pos].comment = _comment.map(|c| c.to_string());
        }
        _ => {
            // collation, conversion,
            // subscription, extension, language, policy,
            // event_trigger, large_object,
            // text_search_*: no catalog modeled — accept.
        }
    }
    // v2.34: COMMENT ON writes a pg_shdescription row in PG —
    // count it as an update on the shared-description catalog
    // (pg_stat_all_tables tracks pg_shdescription itself).
    record_update(eng, ctx.session, ctx.own, SHOBJ_KEY, 1, 0, 0);
    Ok(ExecResult::Command {
        tag: "COMMENT".to_string(),
    })
}

/// v2.16: set an object's schema attribution to an explicit schema
/// (transactional, mirroring note_obj_schema's WriteOp pattern).
pub(crate) fn set_obj_schema_to(eng: &mut Engine, ctx: &mut StmtCtx, key: &str, schema: &str) {
    if eng.db.obj_schema.get(key) != Some(&schema.to_string()) {
        let prev = eng.db.obj_schema.clone();
        eng.db
            .obj_schema
            .insert(key.to_string(), schema.to_string());
        ctx.writes.push(WriteOp::ObjSchemaSet { prev });
    }
}

/// v2.16: `ALTER TABLE t SET SCHEMA s` (PG19 AlterObjectSchemaStmt).
/// Single-namespace engine: a qualified written name renames its
/// storage-key prefix (alter1.t1 -> alter2.t1, via the RENAME TO
/// machinery so FK references, view deps and index table fields
/// follow); an unqualified name keeps its key and only updates the
/// obj_schema attribution (find_table's schema fallback then
/// resolves `s.t` to it). The target schema must exist (3F000).
/// Views addressed through ALTER TABLE take the same path on the
/// views map.
pub(crate) fn alter_set_schema(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    schema: &str,
) -> Result<ExecResult, ExecError> {
    if !eng.db.schemas.iter().any(|s| s == schema) {
        return Err(exec_err(
            "3F000",
            format!("schema \"{}\" does not exist", schema),
        ));
    }
    let is_table = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .is_some();
    if !is_table {
        // View path: rename the views-map key when qualified, else
        // attribution only.
        if eng.db.find_view(name, ctx.snap, ctx.own).is_none() {
            return Err(exec_err(
                "42P01",
                format!("relation \"{}\" does not exist", name),
            ));
        }
        if let Some((_, base)) = name.rsplit_once('.') {
            let new_key = format!("{}.{}", schema, base);
            if new_key != name {
                if eng.db.views.contains_key(&new_key) {
                    return Err(exec_err(
                        "42P07",
                        format!("relation \"{}\" already exists", new_key),
                    ));
                }
                if let Some(vs) = eng.db.views.remove(name) {
                    eng.db.views.insert(new_key.clone(), vs);
                }
                set_obj_schema_to(eng, ctx, &new_key, schema);
                return Ok(ExecResult::Command {
                    tag: "ALTER TABLE".to_string(),
                });
            }
        }
        set_obj_schema_to(eng, ctx, name, schema);
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    if let Some((_, base)) = name.rsplit_once('.') {
        let new_key = format!("{}.{}", schema, base);
        if new_key != name {
            alter_rename_to(eng, ctx, name, &new_key)?;
            set_obj_schema_to(eng, ctx, &new_key, schema);
            move_owned_seqs_schema(eng, ctx, name, schema);
            return Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            });
        }
    }
    set_obj_schema_to(eng, ctx, name, schema);
    move_owned_seqs_schema(eng, ctx, name, schema);
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.36: PG19 — sequences OWNED BY a table's column live in the
/// table's schema and follow it across SET SCHEMA (the
/// foreign_data ft1_c11_seq case: created in public by ADD COLUMN
/// ... serial, then carried into foreign_schema by the table's
/// move, so DROP SCHEMA ... CASCADE reaches it).
fn move_owned_seqs_schema(eng: &mut Engine, ctx: &mut StmtCtx, table: &str, schema: &str) {
    let key = eng.db.table_storage_key(table);
    let mut seq_names: Vec<String> = Vec::new();
    for (sn, vs) in &eng.db.sequences {
        if vs.iter().any(|s| {
            s.owned_by
                .as_ref()
                .is_some_and(|(t, _, _)| t == table || t == &key)
        }) && !seq_names.contains(sn)
        {
            seq_names.push(sn.clone());
        }
    }
    for sn in seq_names {
        set_obj_schema_to(eng, ctx, &sn, schema);
    }
}

// ---------------------------------------------------------------------------
// v2.06: ALTER TABLE ... ALTER CONSTRAINT (PG19 ATExecAlterConstraint)
// ---------------------------------------------------------------------------

/// Validate every visible row of `t` against FK `fk` (used when a
/// constraint becomes ENFORCED: PG19 validates existing rows and the
/// alter fails 23503 on the first violation).
fn validate_fk_rows(
    eng: &mut Engine,
    ctx: &StmtCtx,
    t: &Table,
    table: &str,
    fk: &FkDef,
) -> Result<(), ExecError> {
    // v2.50: PG19 RI_Initial_Check function-privilege rule — the
    // equality operator's function and any implicit cast function
    // are EXECUTE-checked for the role that runs the validation
    // (the referenced table's owner when the bulk check punts).
    if let Some(parent) = eng
        .db
        .find_table(&fk.ref_table, ctx.snap, &ctx.all_xids, ctx.session)
    {
        ri_validate_function_privs(eng, ctx.snap, ctx.own, ctx.session, ctx.role, t, fk, parent)?;
    }
    let mut one = TableMeta::of(t);
    // Single-FK check: judge only this constraint. Invariant across
    // every row, so built once rather than per row.
    one.fks = vec![fk.clone()];
    let rows: Vec<Row> = t
        .rows
        .iter()
        .filter(|rv| row_visible(rv, ctx.snap, &ctx.all_xids))
        .map(|rv| rv.values.clone())
        .collect();
    for values in &rows {
        check_fk_child_row(
            eng,
            ctx.snap,
            ctx.own,
            ctx.session,
            &one,
            table,
            values,
            &[],
            None,
        )?;
    }
    Ok(())
}

/// Validate every visible row of `t` against CHECK constraint `cd`
/// (PG19: 23514 "check constraint ... is violated by some row").
fn validate_check_rows(
    eng: &mut Engine,
    ctx: &StmtCtx,
    t: &Table,
    table: &str,
    cd: &CheckDef,
) -> Result<(), ExecError> {
    let rows: Vec<Row> = t
        .rows
        .iter()
        .filter(|rv| row_visible(rv, ctx.snap, &ctx.all_xids))
        .map(|rv| rv.values.clone())
        .collect();
    let qcols: Vec<QCol> = t
        .columns
        .iter()
        .enumerate()
        .map(|(i, (cn, ct))| QCol {
            qual: table.to_string(),
            name: cn.clone(),
            ty: ct.clone(),
            hidden: false,
            src_ord: i as u32,
        })
        .collect();
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng,
        snap: ctx.snap,
        own: ctx.own,
        all_xids: ctx.all_xids.clone(),
        session: ctx.session,
        role: ctx.role,
        read_only: true,
        depth: 0,
        lock_ids: &mut lock_ids,
        ctes: Vec::new(),
        wctx: None,
        srf_vals: Vec::new(),
        grouping_union: None,
        grouping_frame: Vec::new(),
        priv_scopes: Vec::new(),
        priv_role_override: None,
        hashed_exists: Rc::new(RefCell::new(HashMap::new())),
        immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
        hashed_in: Rc::new(RefCell::new(Vec::new())),
        pending_updates: None,
        write: None,
    };
    for values in &rows {
        let frame = Scope {
            schema: &qcols,
            row: values,
            prov: None,
        };
        let v = eval_expr(&mut q, &[frame], &cd.expr)?;
        if matches!(v, Value::Bool(false)) {
            return Err(exec_err(
                "23514",
                format!(
                    "check constraint \"{}\" of relation \"{}\" is violated by some row",
                    cd.name, table
                ),
            ));
        }
    }
    Ok(())
}

/// v2.43: PG19 ATExecAlterConstrInheritability — flip a NOT NULL
/// constraint's connoinherit. Only contype 'n' constraints can change
/// inheritability (42809 otherwise). NO INHERIT is refused on a
/// partitioned table (0A000) and on a constraint this relation itself
/// inherited (55000, derived coninhcount > 0). Propagation touches the
/// immediate children only in PG, with ATExecSetNotNull recursing from
/// there; here the whole subtree is walked directly:
/// - to NO INHERIT: each child carrying the column's not-null keeps it
///   but it becomes local (nn_local = true); the derived coninhcount
///   drops on its own because the parent no longer carries it for
///   inheritance (locality::parent_carries).
/// - to INHERIT: each descendant lacking the not-null gains it as an
///   inherited copy under the parent's constraint name, after the
///   SET NOT NULL validation (23502 on NULL rows).

/// v2.43: synthesize the not-null CheckDef for a flag-only column
/// whose catalog name (<table>_<col>_not_null) is `con`, if any.
/// An unnamed inline NOT NULL stores no record; PG still lets
/// ALTER CONSTRAINT address it by that name.
fn synth_nn_def(t: &Table, tname: &str, con: &str) -> Option<crate::sql::CheckDef> {
    let bare = tname.rsplit('.').next().unwrap_or(tname);
    for (i, (col, _)) in t.columns.iter().enumerate() {
        if t.not_null.get(i).copied().unwrap_or(false)
            && format!("{}_{}_not_null", bare, col) == con
        {
            return Some(crate::sql::CheckDef {
                name: con.to_string(),
                expr: crate::sql::Expr::IsNull {
                    expr: Box::new(crate::sql::Expr::Column {
                        table: None,
                        name: col.clone(),
                    }),
                    neg: true,
                },
                not_valid: false,
                kind: crate::sql::CheckKind::NotNull,
                no_inherit: false,
                enforced: true,
                is_local: t.nn_local.get(i).copied().unwrap_or(true),
            });
        }
    }
    None
}

fn alter_constraint_inherit(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    t: &Table,
    con: &str,
    inherit: bool,
) -> Result<ExecResult, ExecError> {
    let not_null_err = || {
        exec_err(
            "42809",
            format!(
                "constraint \"{}\" of relation \"{}\" is not a not-null constraint",
                con, name
            ),
        )
    };
    // The named constraint must exist on this relation (any kind).
    let cd = t.checks.iter().find(|c| c.name == con);
    let exists_other = t.fks.iter().any(|f| f.name == con)
        || t.uniques.iter().any(|u| u.name == con)
        || t.pkey.as_ref().is_some_and(|p| p.name == con);
    let cd = match cd {
        Some(c) if c.kind == crate::sql::CheckKind::NotNull => c.clone(),
        Some(_) => return Err(not_null_err()),
        None if exists_other => return Err(not_null_err()),
        None => match synth_nn_def(t, name, con) {
            // v2.43: an unnamed inline NOT NULL has no stored
            // record, but PG addresses it by its catalog name
            // (<table>_<col>_not_null) in ALTER CONSTRAINT.
            Some(s) => s,
            None => {
                return Err(exec_err(
                    "42704",
                    format!(
                        "constraint \"{}\" of relation \"{}\" does not exist",
                        con, name
                    ),
                ));
            }
        },
    };
    let col = crate::sql::check_expr_column(&cd.expr).ok_or_else(|| {
        exec_err(
            "42809",
            format!(
                "constraint \"{}\" of relation \"{}\" is not a not-null constraint",
                con, name
            ),
        )
    })?;
    let target_no_inherit = !inherit;
    if target_no_inherit {
        if t.partition.is_some() {
            return Err(exec_err(
                "0A000",
                format!(
                    "not-null constraint \"{}\" on partitioned table \"{}\" cannot be NO INHERIT",
                    con, name
                ),
            ));
        }
        let cnt = super::locality::con_inhcount(
            &eng.db,
            &ctx.snap,
            &ctx.all_xids,
            ctx.session,
            t,
            &super::locality::ConRef::NotNull(col.clone()),
        );
        if cnt > 0 {
            return Err(exec_err(
                "55000",
                format!(
                    "cannot alter inherited constraint \"{}\" on relation \"{}\"",
                    con, name
                ),
            ));
        }
    }
    if cd.no_inherit == target_no_inherit {
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    let mut next = t.clone();
    if let Some(c) = next
        .checks
        .iter_mut()
        .find(|c| c.name == con && c.kind == crate::sql::CheckKind::NotNull)
    {
        c.no_inherit = target_no_inherit;
    } else {
        // Flag-only not-null: materialize the record so the flip
        // has somewhere to live (PG has a real pg_constraint row).
        let mut rec = cd.clone();
        rec.no_inherit = target_no_inherit;
        next.checks.push(rec);
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    // Immediate children (INHERITS links + partition children).
    let mut children: Vec<String> = Vec::new();
    for (k, vs) in eng.db.tables.iter() {
        if vs
            .last()
            .is_some_and(|ct| ct.inherits.iter().any(|p| p == name))
            && !children.contains(k)
        {
            children.push(k.clone());
        }
    }
    if let Some(p) = t.partition.as_ref() {
        for ch in &p.children {
            if !children.contains(ch) {
                children.push(ch.clone());
            }
        }
    }
    if target_no_inherit {
        for ch in &children {
            let Some(ct) = eng
                .db
                .find_table(ch, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned()
            else {
                continue;
            };
            let Some(ci) = ct.column_index(&col) else {
                continue;
            };
            if !ct.not_null.get(ci).copied().unwrap_or(false) {
                continue;
            }
            let mut cnext = ct.clone();
            if cnext.nn_local.len() < cnext.columns.len() {
                cnext.nn_local.resize(cnext.columns.len(), true);
            }
            cnext.nn_local[ci] = true;
            // The stored NotNull record's own locality bit drives
            // pg_constraint.conislocal when a named record exists.
            for c in cnext.checks.iter_mut() {
                if c.kind == crate::sql::CheckKind::NotNull
                    && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col.as_str())
                {
                    c.is_local = true;
                }
            }
            alter_swap(eng, ctx, ch, None, cnext, None)?;
        }
    } else {
        // Whole subtree (BFS over the same child relation).
        let mut order: Vec<String> = children.clone();
        let mut i = 0;
        while i < order.len() {
            let cur = order[i].clone();
            i += 1;
            for (k, vs) in eng.db.tables.iter() {
                if vs
                    .last()
                    .is_some_and(|ct| ct.inherits.iter().any(|p| p == &cur))
                    && !order.contains(k)
                {
                    order.push(k.clone());
                }
            }
        }
        for ch in &order {
            let Some(ct) = eng
                .db
                .find_table(ch, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned()
            else {
                continue;
            };
            let Some(ci) = ct.column_index(&col) else {
                continue;
            };
            if ct.not_null.get(ci).copied().unwrap_or(false) {
                // v2.43: a descendant's own NO INHERIT not-null on
                // this column blocks the parent's INHERIT flip
                // (PG19 ATExecAlterConstrInheritability; inherit.sql
                // scenario 3, inh_nn3's nn3_f1).
                if let Some(rec) = ct.checks.iter().find(|c| {
                    c.kind == crate::sql::CheckKind::NotNull
                        && c.no_inherit
                        && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col.as_str())
                }) {
                    return Err(exec_err(
                        "55000",
                        format!(
                            "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"",
                            rec.name, ch
                        ),
                    ));
                }
                // v2.43: re-inherit — a copy localized by the
                // earlier NO INHERIT flip (the same-named record,
                // or a flag-only nn_local copy with no record of
                // its own) merges back into the inherited
                // constraint: it stops being local. An independent
                // differently-named local definition stays local.
                let mut cnext = ct.clone();
                let mut changed = false;
                let rec_named = cnext
                    .checks
                    .iter()
                    .any(|c| c.kind == crate::sql::CheckKind::NotNull && c.name == con);
                let rec_other = cnext.checks.iter().any(|c| {
                    c.kind == crate::sql::CheckKind::NotNull
                        && c.name != con
                        && crate::sql::check_expr_column(&c.expr).as_deref() == Some(col.as_str())
                });
                if cnext.nn_local.get(ci).copied().unwrap_or(false) && (rec_named || !rec_other) {
                    if cnext.nn_local.len() < cnext.columns.len() {
                        cnext.nn_local.resize(cnext.columns.len(), true);
                    }
                    cnext.nn_local[ci] = false;
                    changed = true;
                }
                for c in cnext.checks.iter_mut() {
                    if c.kind == crate::sql::CheckKind::NotNull && c.name == con && c.is_local {
                        c.is_local = false;
                        changed = true;
                    }
                }
                if changed {
                    alter_swap(eng, ctx, ch, None, cnext, None)?;
                }
                continue;
            }
            // SET NOT NULL validation (PG19 ATExecSetNotNull scan).
            let has_null = ct
                .rows
                .iter()
                .filter(|rv| row_visible(rv, ctx.snap, &ctx.all_xids))
                .any(|rv| matches!(rv.values.get(ci), Some(Value::Null) | None));
            if has_null {
                return Err(exec_err(
                    "23502",
                    format!(
                        "column \"{}\" of relation \"{}\" contains null values",
                        col, ch
                    ),
                ));
            }
            let mut cnext = ct.clone();
            if cnext.not_null.len() < cnext.columns.len() {
                cnext.not_null.resize(cnext.columns.len(), false);
            }
            if cnext.nn_local.len() < cnext.columns.len() {
                cnext.nn_local.resize(cnext.columns.len(), true);
            }
            cnext.not_null[ci] = true;
            cnext.nn_local[ci] = false;
            let mut ncd = cd.clone();
            ncd.is_local = false;
            ncd.no_inherit = false;
            cnext.checks.push(ncd);
            alter_swap(eng, ctx, ch, None, cnext, None)?;
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.43: PG19's true attinhcount for a column: the sum over
/// direct parents carrying the column of (their attinhcount plus
/// one when their copy is local).
fn recursive_att_inhcount(eng: &Engine, ctx: &StmtCtx, tname: &str, col: &str, depth: u32) -> i64 {
    if depth > 64 {
        return 0;
    }
    if eng
        .db
        .find_table(tname, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
    {
        return 0;
    }
    let mut n: i64 = 0;
    for pname in constraint_parents(eng, ctx, tname) {
        if let Some(pt) = eng
            .db
            .find_table(&pname, ctx.snap, &ctx.all_xids, ctx.session)
        {
            if let Some(pi) = pt.column_index(col) {
                n += recursive_att_inhcount(eng, ctx, &pname, col, depth + 1)
                    + i64::from(pt.att_local.get(pi).copied().unwrap_or(false));
            }
        }
    }
    n
}

/// v2.43: PG19's inherited-column guard shared by ALTER COLUMN TYPE
/// and RENAME COLUMN (ATExecAlterColumnType / renameatt_internal):
/// a descendant blocks the operation when its column attinhcount
/// exceeds the number of its direct parents inside the altered
/// table's hierarchy (find_all_inheritors' numparents) — i.e. the
/// column also arrives from outside this hierarchy. Returns the
/// blocking descendant's name.
fn inherited_column_blocker(eng: &Engine, ctx: &StmtCtx, root: &str, col: &str) -> Option<String> {
    let descendants = constraint_descendants(eng, ctx, root);
    for child in &descendants {
        let Some(ct) = eng
            .db
            .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
        else {
            continue;
        };
        if ct.column_index(col).is_none() {
            continue;
        }
        let inh = recursive_att_inhcount(eng, ctx, child, col, 0);
        let numparents = constraint_parents(eng, ctx, child)
            .iter()
            .filter(|p| p.as_str() == root || descendants.contains(p))
            .count() as i64;
        if inh > numparents {
            return Some(child.clone());
        }
    }
    None
}

/// v2.43: direct parents of `table` for constraint purposes: plain
/// inheritance parents plus the partition parent, if any.
fn constraint_parents(eng: &Engine, ctx: &StmtCtx, table: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(t) = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
    {
        for p in &t.inherits {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
        if let Some(p) = t.partition.as_ref().and_then(|pi| pi.parent.clone()) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// v2.43: every descendant relation of `table` (plain inheritance
/// plus the partition tree), excluding `table` itself.
fn constraint_descendants(eng: &Engine, ctx: &StmtCtx, table: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in inheritance_descendants(&eng.db, table) {
        if d != table && !out.contains(&d) {
            out.push(d);
        }
    }
    for d in partition_descendants(eng, ctx, table) {
        if !out.contains(&d) {
            out.push(d);
        }
    }
    // v2.43: session TEMP tables can sit in an inheritance tree
    // too (inherit.sql parent1/parent2/childtab); the catalog scan
    // above does not see them.
    let mut frontier: Vec<String> = vec![table.to_string()];
    frontier.extend(out.iter().cloned());
    while let Some(cur) = frontier.pop() {
        if let Some(tm) = eng.db.temp_tables.get(&ctx.session) {
            for (k, t) in tm.iter() {
                if t.inherits.iter().any(|p| p == &cur) && !out.contains(k) && !frontier.contains(k)
                {
                    out.push(k.clone());
                    frontier.push(k.clone());
                }
            }
        }
    }
    out
}

fn set_check_enforced(eng: &mut Engine, ctx: &StmtCtx, tname: &str, con: &str, e: bool) {
    if let Some(tt) = eng
        .db
        .find_table_mut(tname, ctx.snap, &ctx.all_xids, ctx.session)
    {
        if let Some(cd) = tt
            .checks
            .iter_mut()
            .find(|c| c.name == con && c.kind == crate::sql::CheckKind::Check)
        {
            cd.enforced = e;
            // v2.43: convalidated tracks enforceability flips — a
            // NOT ENFORCED constraint is always marked NOT VALID in
            // PG19, and becoming ENFORCED here means the caller
            // validated the rows.
            cd.not_valid = !e;
        }
    }
}

/// v2.43: PG19 ATExecAlterCheckConstrEnforceability. `root` is the
/// named table's current catalog row; `con` names a CHECK constraint
/// on it. See the caller for the model summary.
fn alter_check_enforceability(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    root: &Table,
    name: &str,
    con: &str,
    enforced: bool,
    only: bool,
) -> Result<ExecResult, ExecError> {
    let root_cd = root
        .checks
        .iter()
        .find(|c| c.name == con && c.kind == crate::sql::CheckKind::Check)
        .cloned()
        .expect("caller checked the constraint exists");
    let descendants = constraint_descendants(eng, ctx, name);
    // Descendants carrying a same-named CHECK, with their defs.
    let mut carriers: Vec<(String, crate::sql::CheckDef)> = Vec::new();
    if !root_cd.no_inherit {
        for dname in &descendants {
            if let Some(dt) = eng
                .db
                .find_table(dname, ctx.snap, &ctx.all_xids, ctx.session)
            {
                if let Some(dcd) = dt
                    .checks
                    .iter()
                    .find(|c| c.name == con && c.kind == crate::sql::CheckKind::Check)
                    .cloned()
                {
                    carriers.push((dname.clone(), dcd));
                }
            }
        }
    }
    if only && !root_cd.no_inherit && !descendants.is_empty() {
        // PG19: the flip must reach every child; ONLY refuses.
        let mut e = exec_err(
            "42P16",
            "constraint must be altered on child tables too".to_string(),
        );
        e.hint = Some("Do not specify the ONLY keyword.".to_string());
        return Err(e);
    }
    if enforced {
        // Validate every relation whose copy is becoming enforced
        // (root first, then descendants; a violation names the
        // offending relation, 23514).
        if !root_cd.enforced || root_cd.not_valid {
            validate_check_rows(eng, ctx, root, name, &root_cd)?;
        }
        for (dname, dcd) in &carriers {
            if !dcd.enforced || dcd.not_valid {
                let dt = eng
                    .db
                    .find_table(dname, ctx.snap, &ctx.all_xids, ctx.session)
                    .cloned()
                    .expect("carrier table exists");
                validate_check_rows(eng, ctx, &dt, dname, dcd)?;
            }
        }
        set_check_enforced(eng, ctx, name, con, true);
        for (dname, _) in &carriers {
            set_check_enforced(eng, ctx, dname, con, true);
        }
    } else {
        // A child cannot be weakened while a parent outside this
        // ALTER remains ENFORCED (42P17).
        for pname in constraint_parents(eng, ctx, name) {
            let penforced = eng
                .db
                .find_table(&pname, ctx.snap, &ctx.all_xids, ctx.session)
                .and_then(|pt| {
                    pt.checks
                        .iter()
                        .find(|c| c.name == con && c.kind == crate::sql::CheckKind::Check)
                        .map(|c| c.enforced)
                })
                .unwrap_or(false);
            if penforced {
                let mut e = exec_err(
                    "42P17",
                    format!(
                        "cannot mark inherited constraint \"{}\" as NOT ENFORCED",
                        con
                    ),
                );
                e.detail = Some(format!(
                    "The matching constraint on parent table \"{}\" is ENFORCED.",
                    pname
                ));
                return Err(e);
            }
        }
        // Flip the subtree; a descendant with another ENFORCED
        // parent outside this ALTER keeps its enforced state
        // (merged enforceability, PG19), and a descendant that
        // stays enforced shields its own subtree the same way.
        // will_flip is the memoized fixpoint over the parent DAG:
        // a carrier flips iff no parent holds an ENFORCED copy
        // that does not itself flip.
        fn parent_enforced(eng: &Engine, ctx: &StmtCtx, pname: &str, con: &str) -> bool {
            eng.db
                .find_table(pname, ctx.snap, &ctx.all_xids, ctx.session)
                .and_then(|pt| {
                    pt.checks
                        .iter()
                        .find(|c| c.name == con && c.kind == crate::sql::CheckKind::Check)
                        .map(|c| c.enforced)
                })
                .unwrap_or(false)
        }
        fn will_flip(
            eng: &Engine,
            ctx: &StmtCtx,
            root: &str,
            carriers: &[(String, crate::sql::CheckDef)],
            con: &str,
            tname: &str,
            memo: &mut Vec<(String, bool)>,
        ) -> bool {
            if tname == root {
                return true;
            }
            if let Some((_, v)) = memo.iter().find(|(n, _)| n == tname) {
                return *v;
            }
            if !carriers.iter().any(|(n, _)| n == tname) {
                return false;
            }
            // Provisional false guards against (impossible) cycles.
            memo.push((tname.to_string(), false));
            let blocked = constraint_parents(eng, ctx, tname).iter().any(|p| {
                parent_enforced(eng, ctx, p, con)
                    && !will_flip(eng, ctx, root, carriers, con, p, memo)
            });
            let v = !blocked;
            if let Some(e) = memo.iter_mut().find(|(n, _)| n == tname) {
                e.1 = v;
            }
            v
        }
        let mut memo: Vec<(String, bool)> = Vec::new();
        let mut flipset: Vec<String> = vec![name.to_string()];
        for (dname, _) in &carriers {
            if will_flip(eng, ctx, name, &carriers, con, dname, &mut memo) {
                flipset.push(dname.clone());
            }
        }
        for dname in &flipset {
            set_check_enforced(eng, ctx, dname, con, false);
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn alter_alter_constraint(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    con: &str,
    deferrable: Option<bool>,
    initially: Option<bool>,
    enforced: Option<bool>,
    inherit: Option<bool>,
    only: bool,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    // v2.43: inheritability flips are a self-contained path.
    if let Some(inh) = inherit {
        return alter_constraint_inherit(eng, ctx, name, &t, con, inh);
    }
    // v2.55: PG19 ATExecAlterConstraint — altering a constraint that
    // is a partition clone (conparentid != 0) is 55000, naming the
    // ancestor it derives from. Two shapes: a referencing-side clone
    // (stored FK with is_local == false; the ancestor is the family's
    // local FK up the partition chain) and a referenced-side clone
    // (a name in the FK's stored ref_clones; the ancestor is the FK
    // itself on this same table). Propagation from the parent (the
    // AlterConstraint dispatch arm) is exempt.
    let propagating = ALTER_CONSTRAINT_PROPAGATING.with(|c| c.get());
    if !propagating && let Some(fk) = t.fks.iter().find(|f| f.name == con) {
        if !fk.is_local {
            let leaf = |s: &str| s.rsplit('.').next().unwrap_or(s).to_string();
            let mut anc = (fk.name.clone(), leaf(name));
            let mut cur = name.to_string();
            for _ in 0..10_000 {
                let Some(par) = eng
                    .db
                    .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|x| x.partition.as_ref())
                    .and_then(|p| p.parent.clone())
                else {
                    break;
                };
                let Some(pt) = eng
                    .db
                    .find_table(&par, ctx.snap, &ctx.all_xids, ctx.session)
                else {
                    break;
                };
                match pt.fks.iter().find(|f| f.name == con) {
                    Some(pf) if pf.is_local => {
                        anc = (pf.name.clone(), leaf(&par));
                        break;
                    }
                    Some(_) => {
                        cur = par;
                    }
                    None => break,
                }
            }
            let mut e = exec_err(
                "55000",
                format!(
                    "cannot alter constraint \"{}\" on relation \"{}\"",
                    con,
                    leaf(name)
                ),
            );
            e.detail = Some(format!(
                "Constraint \"{}\" is derived from constraint \"{}\" of relation \"{}\".",
                con, anc.0, anc.1
            ));
            e.hint = Some("You may alter the constraint it derives from instead.".to_string());
            return Err(e);
        }
    } else if !propagating
        && let Some(owner) = t
            .fks
            .iter()
            .find(|f| f.ref_clones.iter().any(|(_, nm, _)| nm == con))
    {
        let leaf = name.rsplit('.').next().unwrap_or(name);
        let mut e = exec_err(
            "55000",
            format!(
                "cannot alter constraint \"{}\" on relation \"{}\"",
                con, leaf
            ),
        );
        e.detail = Some(format!(
            "Constraint \"{}\" is derived from constraint \"{}\" of relation \"{}\".",
            con, owner.name, leaf
        ));
        e.hint = Some("You may alter the constraint it derives from instead.".to_string());
        return Err(e);
    }
    let mut next = t.clone();
    if let Some(fk) = next.fks.iter_mut().find(|f| f.name == con) {
        if let Some(d) = deferrable {
            fk.deferrable = d;
            if !d {
                fk.initially_deferred = false;
            }
        }
        if let Some(i) = initially {
            fk.initially_deferred = i;
            if i {
                fk.deferrable = true;
            }
        }
        if let Some(e) = enforced {
            if e && !fk.enforced {
                // PG19: becoming ENFORCED validates existing rows.
                let mut fk_now = fk.clone();
                fk_now.enforced = true;
                validate_fk_rows(eng, ctx, &t, name, &fk_now)?;
            }
            fk.enforced = e;
            // v2.48: PG19 ATExecAlterConstraint phase 2 — any
            // enforceability alteration sets convalidated :=
            // is_enforced (tablecmds.c: "the convalidated status is
            // irrelevant when NOT ENFORCED, but for consistency it
            // is set appropriately"; becoming ENFORCED revalidates
            // in phase 3). foreign_key.sql fk_con sequence:
            // (t,t,t,t) -> NOT ENFORCED NOT DEFERRABLE -> (f,f,f,f).
            fk.not_valid = !e;
        }
    } else if next
        .checks
        .iter()
        .any(|c| c.name == con && c.kind == crate::sql::CheckKind::Check)
    {
        if deferrable.is_some() || initially.is_some() {
            return Err(exec_err(
                "42809",
                format!(
                    "constraint \"{}\" of relation \"{}\" is not a foreign key constraint",
                    con, name
                ),
            ));
        }
        if let Some(e) = enforced {
            // v2.43: full PG19 enforceability model
            // (ATExecAlterCheckConstrEnforceability): the flip
            // recurses the whole inheritance + partition subtree,
            // validates it when becoming ENFORCED, respects
            // NO INHERIT, and refuses ONLY / child-side weakening.
            // It mutates the catalog directly and returns here.
            return alter_check_enforceability(eng, ctx, &t, name, con, e, only);
        }
    } else if t.uniques.iter().any(|u| u.name == con)
        || t.pkey.as_ref().is_some_and(|p| p.name == con)
    {
        // v2.07: PG19 ATExecAlterConstraint — deferrability can only
        // be altered on FOREIGN KEY constraints, and enforceability
        // only on FK/CHECK (tablecmds.c). Both clause families error
        // on a UNIQUE/PK constraint; there is no catalog update.
        if deferrable.is_some() || initially.is_some() {
            return Err(exec_err(
                "42809",
                format!(
                    "constraint \"{}\" of relation \"{}\" is not a foreign key constraint",
                    con, name
                ),
            ));
        }
        if enforced.is_some() {
            return Err(exec_err(
                "42809",
                format!(
                    "cannot alter enforceability of constraint \"{}\" of relation \"{}\"",
                    con, name
                ),
            ));
        }
    } else {
        return Err(exec_err(
            "42704",
            format!(
                "constraint \"{}\" of relation \"{}\" does not exist",
                con, name
            ),
        ));
    }
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.07: PG19 parse_utilcmd.c transformIndexConstraints — an index
/// adopted by a PRIMARY KEY / UNIQUE constraint must have default
/// sorting behavior on every key column: no DESC / NULLS FIRST
/// options (pg_index.indoption == 0), the column's own collation, and
/// the type's default opclass. Anything else is 42809 with the
/// per-column message. Column collations are not otherwise modeled
/// on Table, so an explicitly named index collation other than
/// "default" counts as non-default here.
pub(crate) fn check_using_index_sorting(
    t: &Table,
    def: &crate::index::IndexDef,
) -> Result<(), ExecError> {
    use crate::storage::ColType;
    fn default_opclass(ct: &ColType) -> Option<&'static str> {
        Some(match ct {
            ColType::SmallInt => "int2_ops",
            ColType::Int | ColType::Regclass => "int4_ops",
            ColType::BigInt => "int8_ops",
            ColType::Float => "float8_ops",
            ColType::Float4 => "float4_ops",
            ColType::Numeric(_) => "numeric_ops",
            ColType::Text | ColType::Varchar(_) => "text_ops",
            ColType::Char(_) => "bpchar_ops",
            ColType::Bool => "bool_ops",
            ColType::Date => "date_ops",
            ColType::Timestamp => "timestamp_ops",
            ColType::Timestamptz => "timestamptz_ops",
            ColType::Time => "time_ops",
            ColType::TimeTz => "timetz_ops",
            ColType::Interval => "interval_ops",
            ColType::Uuid => "uuid_ops",
            ColType::Bytea => "bytea_ops",
            _ => return None,
        })
    }
    for (i, &ci) in def.cols.iter().enumerate() {
        let bad_sort = def.desc.get(i).copied().unwrap_or(false)
            || def.nulls_first.get(i).copied().unwrap_or(false);
        let bad_collate = matches!(
            def.collates.get(i),
            Some(Some(c)) if !c.eq_ignore_ascii_case("default")
        );
        let bad_opclass = match (
            def.opclasses.get(i),
            t.columns.get(ci).map(|(_, ct)| default_opclass(ct)),
        ) {
            (Some(Some(op)), Some(Some(dflt))) => !op.eq_ignore_ascii_case(dflt),
            _ => false,
        };
        if bad_sort || bad_collate || bad_opclass {
            return Err(exec_err(
                "42809",
                format!(
                    "index \"{}\" column number {} does not have default sorting behavior",
                    def.name,
                    i + 1
                ),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// v2.06: ALTER TABLE ... ADD PRIMARY KEY USING INDEX (PG19
// transformIndexConstraints / ATExecAddConstraint over an index)
// ---------------------------------------------------------------------------

pub(crate) fn alter_add_primary_key_using_index(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    index_name: &str,
    con_name: Option<&str>,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    if t.pkey.is_some() {
        return Err(exec_err(
            "42P16",
            format!(
                "multiple primary keys for table \"{}\" are not allowed",
                name
            ),
        ));
    }
    // v2.49: PG19 ATExecAddConstraint — ADD CONSTRAINT USING INDEX
    // is not supported on partitioned tables (0A000; create_index's
    // partitioned cwi_test case).
    if t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
        return Err(exec_err(
            "0A000",
            "ALTER TABLE / ADD CONSTRAINT USING INDEX is not supported on partitioned tables"
                .to_string(),
        ));
    }
    let def = eng
        .db
        .visible_indexes_for(name, ctx.snap, &ctx.all_xids, ctx.session)
        .into_iter()
        .find(|ix| ix.def.name.eq_ignore_ascii_case(index_name))
        .map(|ix| ix.def.clone());
    let def = match def {
        Some(d) => d,
        None => {
            // PG19: an index by that name on ANOTHER table is a
            // different error than no such index at all.
            let elsewhere = eng
                .db
                .tables
                .keys()
                .filter(|tn| tn.as_str() != name)
                .any(|tn| {
                    eng.db
                        .visible_indexes_for(tn, ctx.snap, &ctx.all_xids, ctx.session)
                        .iter()
                        .any(|ix| ix.def.name.eq_ignore_ascii_case(index_name))
                });
            if elsewhere {
                return Err(exec_err(
                    "42809",
                    format!(
                        "index \"{}\" does not belong to table \"{}\"",
                        index_name, name
                    ),
                ));
            }
            return Err(exec_err(
                "42704",
                format!("index \"{}\" does not exist", index_name),
            ));
        }
    };
    if !def.unique {
        return Err(exec_err_detail(
            "42809",
            format!("\"{}\" is not a unique index", index_name),
            "Cannot create a primary key or unique constraint using such an index.",
        ));
    }
    // v2.08: PG19 catalog/index.c — an NND index cannot back a
    // PRIMARY KEY (42P16).
    if def.nulls_not_distinct {
        return Err(exec_err(
            "42P16",
            format!(
                "primary keys cannot use NULLS NOT DISTINCT indexes (index \"{}\")",
                index_name
            ),
        ));
    }
    check_using_index_sorting(&t, &def)?;
    // v2.49: PG19 ATExecAddConstraint over an index constraint
    // (tablecmds.c, index_check_primary_key via ATAddConstraint's
    // PK path): adding a PRIMARY KEY marks the index's key columns
    // NOT NULL — it does not require them to be so already (the
    // create_index cwi_test section proves it: plain nullable
    // columns become NOT NULL in \d output). The constraint takes
    // the index's name unless ADD CONSTRAINT named it, in which
    // case PG renames the index to the constraint name.
    let final_name = con_name.unwrap_or(&def.name).to_string();
    if final_name != def.name {
        rename_index_internal(eng, ctx, &def.name, &final_name)?;
    }
    let mut next = t.clone();
    for &ci in def.cols.iter() {
        if let Some(slot) = next.not_null.get_mut(ci) {
            *slot = true;
        }
    }
    next.pkey = Some(UniqueDef::plain(final_name, def.col_names.clone()));
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

// ---------------------------------------------------------------------------
// v2.07: ALTER TABLE ... ADD UNIQUE USING INDEX (PG19
// transformIndexConstraints): the unique index becomes a UNIQUE
// constraint named after the index. Unlike PRIMARY KEY, the index
// columns need not be NOT NULL.
// ---------------------------------------------------------------------------

pub(crate) fn alter_add_unique_using_index(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    index_name: &str,
    con_name: Option<&str>,
) -> Result<ExecResult, ExecError> {
    let t = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    // v2.49: partitioned-root rejection, as in the PK variant.
    if t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
        return Err(exec_err(
            "0A000",
            "ALTER TABLE / ADD CONSTRAINT USING INDEX is not supported on partitioned tables"
                .to_string(),
        ));
    }
    let def = eng
        .db
        .visible_indexes_for(name, ctx.snap, &ctx.all_xids, ctx.session)
        .into_iter()
        .find(|ix| ix.def.name.eq_ignore_ascii_case(index_name))
        .map(|ix| ix.def.clone());
    let def = match def {
        Some(d) => d,
        None => {
            let elsewhere = eng
                .db
                .tables
                .keys()
                .filter(|tn| tn.as_str() != name)
                .any(|tn| {
                    eng.db
                        .visible_indexes_for(tn, ctx.snap, &ctx.all_xids, ctx.session)
                        .iter()
                        .any(|ix| ix.def.name.eq_ignore_ascii_case(index_name))
                });
            if elsewhere {
                return Err(exec_err(
                    "42809",
                    format!(
                        "index \"{}\" does not belong to table \"{}\"",
                        index_name, name
                    ),
                ));
            }
            return Err(exec_err(
                "42704",
                format!("index \"{}\" does not exist", index_name),
            ));
        }
    };
    if !def.unique {
        return Err(exec_err_detail(
            "42809",
            format!("\"{}\" is not a unique index", index_name),
            "Cannot create a primary key or unique constraint using such an index.",
        ));
    }
    check_using_index_sorting(&t, &def)?;
    // v2.49: the constraint takes the index's name unless ADD
    // CONSTRAINT named it (PG then renames the index); a name
    // collision with an existing constraint is 42710.
    let final_name = con_name.unwrap_or(&def.name).to_string();
    if t.uniques.iter().any(|u| u.name == final_name)
        || t.pkey.as_ref().is_some_and(|p| p.name == final_name)
        || t.checks.iter().any(|c| c.name == final_name)
        || t.fks.iter().any(|f| f.name == final_name)
    {
        return Err(exec_err(
            "42710",
            format!(
                "constraint \"{}\" for relation \"{}\" already exists",
                final_name, name
            ),
        ));
    }
    if final_name != def.name {
        rename_index_internal(eng, ctx, &def.name, &final_name)?;
    }
    let mut next = t.clone();
    // v2.08: the new constraint adopts the index's null treatment
    // (PG19: the constraint's index IS this index).
    let mut udef = UniqueDef::plain(final_name, def.col_names.clone());
    udef.nulls_not_distinct = def.nulls_not_distinct;
    next.uniques.push(udef);
    alter_swap(eng, ctx, name, None, next, None)?;
    Ok(ExecResult::Command {
        tag: "ALTER TABLE".to_string(),
    })
}

/// v2.14: ALTER TABLE name {ENABLE|DISABLE} [ALWAYS|REPLICA] TRIGGER
/// {name|ALL|USER} (PG19 EnableDisableTrigger). Stored TriggerDefs
/// are all user triggers, so ALL and USER both mean every def on the
/// relation. A trigger inherited from a partitioned/inheritance
/// parent is toggled on the ancestor that stores it (this engine
/// keeps one def per trigger on the defining relation; PG stores
/// per-partition clones toggled by tgparentid — the parent-addressed
/// cases behave identically).
pub(crate) fn alter_set_trigger_enabled(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    tname: Option<&str>,
    mode: u8,
    _only: bool,
) -> Result<ExecResult, ExecError> {
    // Views carry their triggers on ViewDef.
    if eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && eng.db.find_view(name, ctx.snap, ctx.own).is_some()
    {
        let mut triggers = crate::exec::views::view_triggers(eng, ctx, name);
        match tname {
            None => {
                for t in triggers.iter_mut() {
                    t.tgenabled = mode;
                }
            }
            Some(tn) => {
                if !triggers.iter().any(|t| t.name == tn) {
                    return Err(exec_err(
                        "42704",
                        format!(
                            "trigger \"{}\" for relation \"{}\" does not exist",
                            tn, name
                        ),
                    ));
                }
                for t in triggers.iter_mut() {
                    if t.name == tn {
                        t.tgenabled = mode;
                    }
                }
            }
        }
        crate::exec::views::mutate_view_triggers(eng, ctx, name, triggers)?;
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    let prev = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    // Direct hit on this relation (or ALL/USER).
    let direct = match tname {
        None => true,
        Some(tn) => prev.triggers.iter().any(|t| t.name == tn),
    };
    if direct {
        let mut next = prev.clone();
        for t in next.triggers.iter_mut() {
            if tname.is_none() || t.name == tname.unwrap() {
                t.tgenabled = mode;
            }
        }
        commit_table_version(eng, ctx, name, prev, next);
        return Ok(ExecResult::Command {
            tag: "ALTER TABLE".to_string(),
        });
    }
    // Inherited trigger: toggle the storing ancestor's def.
    let tn = tname.unwrap();
    let mut ancestor = prev.partition.as_ref().and_then(|p| p.parent.clone());
    while let Some(a) = ancestor {
        let Some(at) = eng
            .db
            .find_table(&a, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned()
        else {
            break;
        };
        if at.triggers.iter().any(|t| t.name == tn) {
            let mut next = at.clone();
            for t in next.triggers.iter_mut() {
                if t.name == tn {
                    t.tgenabled = mode;
                }
            }
            commit_table_version(eng, ctx, &a, at, next);
            return Ok(ExecResult::Command {
                tag: "ALTER TABLE".to_string(),
            });
        }
        ancestor = at.partition.as_ref().and_then(|p| p.parent.clone());
    }
    Err(exec_err(
        "42704",
        format!(
            "trigger \"{}\" for relation \"{}\" does not exist",
            tn, name
        ),
    ))
}
