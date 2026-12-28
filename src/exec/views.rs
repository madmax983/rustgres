// v1.78 mechanical split: moved verbatim from src/exec.rs (66049-66203).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ============================================================================
// v0.9: views.
// ============================================================================

/// v2.65: true when the stored dependency closure of view `start`
/// (following ViewDef.deps through the views map) contains a cycle.
/// PG permits mutually-recursive view definitions (the recursion is
/// only detected when such a view is expanded), so any code that
/// walks the closure by expansion must check this first.
pub(crate) fn view_dep_closure_cycles(db: &crate::storage::Database, start: &str) -> bool {
    fn key_of(db: &crate::storage::Database, name: &str) -> Option<String> {
        if db.views.contains_key(name) {
            Some(name.to_string())
        } else {
            db.view_suffix_key(name)
        }
    }
    fn live_deps(db: &crate::storage::Database, key: &str) -> Vec<String> {
        db.views
            .get(key)
            .and_then(|vs| vs.iter().rev().find(|v| v.dropped_xmax == 0))
            .map(|v| v.deps.clone())
            .unwrap_or_default()
    }
    let Some(start_key) = key_of(db, start) else {
        return false;
    };
    // Iterative DFS with a path set: a dep that resolves to a key
    // already on the current path closes a cycle.
    let mut stack: Vec<(String, usize)> = vec![(start_key.clone(), 0)];
    let mut on_path: Vec<String> = vec![start_key];
    let mut deps_stack: Vec<Vec<String>> = vec![live_deps(db, &on_path[0])];
    while let Some((_, idx)) = stack.last_mut() {
        let deps = &deps_stack[deps_stack.len() - 1];
        if *idx >= deps.len() {
            stack.pop();
            deps_stack.pop();
            on_path.pop();
            continue;
        }
        let dep = deps[*idx].clone();
        *idx += 1;
        let Some(k) = key_of(db, &dep) else {
            continue;
        };
        if on_path.contains(&k) {
            return true;
        }
        on_path.push(k.clone());
        deps_stack.push(live_deps(db, &k));
        stack.push((k, 0));
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_create_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    query: &str,
    col_aliases: &[String],
    or_replace: bool,
    security_invoker: bool,
    reloptions: &[(String, String)],
    check_option: crate::storage::CheckOption,
    matview: bool,
    with_data: bool,
) -> Result<ExecResult, ExecError> {
    // v2.55 finisher: existence is scoped to the TARGET schema
    // (PG namespace rules) — a same-leaf table or view in another
    // schema does not block. The visibility-aware find paths cannot
    // answer this (their suffix fallback resolves cross-schema).
    let target_schema = create_schema_of(eng, ctx, name);
    let leaf = name.rsplit('.').next().unwrap_or(name);
    let (table_exists, existing) = relations_in_schema(eng, ctx, &target_schema, leaf);
    // A table by this name blocks the view (Postgres shares the namespace).
    if table_exists {
        return Err(exec_err(
            "42P07",
            format!("relation \"{}\" already exists", name),
        ));
    }
    if existing && !or_replace {
        return Err(exec_err(
            "42P07",
            format!("relation \"{}\" already exists", name),
        ));
    }
    if existing {
        // v0.11: OR REPLACE requires ownership of the existing view.
        require_view_owner(eng, ctx, name)?;
    }
    // The query must parse, and must not reference the view itself
    // (checked by the parser) or unknown relations.
    let stmt = parse_statement(query).map_err(sql_err)?;
    let select = match stmt {
        Stmt::Select(s) => s,
        _ => {
            return Err(exec_err(
                "42601",
                "CREATE VIEW query must be a SELECT".to_string(),
            ));
        }
    };
    // v1.96: USAGE on cast targets in the view query (PG19).
    check_select_cast_usages(eng, ctx, &select)?;
    // v2.21: output collation states of the new definition
    // (derivation errors propagate, as PG's analysis would raise
    // them at CREATE VIEW). Stored on the definition; a position
    // whose state stays a deferred conflict on a collatable type
    // is the view.c "could not determine" error (42P22).
    let cctx = crate::exec::collate::CollCtx::from_stmt(eng, ctx);
    let new_out_states = crate::exec::collate::stmt_output_states(&cctx, &select, None, 0)?;
    let new_col_collations: Vec<Option<String>> = new_out_states
        .iter()
        .map(|c| match c.state.strength {
            crate::exec::collate::CollStrength::None => None,
            _ => c.state.name.clone(),
        })
        .collect();
    {
        // NOTE: deliberately no describe_select here — the output
        // types from stmt_output_states are the static types PG's
        // analysis would use, and describe has pre-existing panic
        // paths on fresh CREATE VIEW bodies (e.g. one-arg timezone()
        // in func_result_type) that the base create path never
        // reached.
        for (i, c) in new_out_states.iter().enumerate() {
            if c.state.strength == crate::exec::collate::CollStrength::Conflict {
                let ty = c.ty.clone();
                if crate::sql::col_type_collatable(&ty, None) {
                    let cname = col_aliases
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| c.name.clone());
                    return Err(exec_err(
                        "42P22",
                        format!(
                            "could not determine which collation to use for view column \"{}\"",
                            cname
                        ),
                    ));
                }
            }
        }
    }
    // v2.16: PG19 checkViewColumns — OR REPLACE may append columns
    // but cannot drop them, rename them, or change a column's type
    // (incl. typmod) or collation (all 42P16). Lenient when either
    // side's output shape cannot be described.
    if existing && or_replace {
        if let Some(old_view) = eng.db.find_view(name, ctx.snap, ctx.own).cloned() {
            if let Ok(old_stmt) = parse_statement(&old_view.query) {
                if let Stmt::Select(old_select) = old_stmt {
                    let described = (
                        describe_select(eng, ctx.snap, ctx.own, ctx.session, &old_select, &[], &[]),
                        describe_select(eng, ctx.snap, ctx.own, ctx.session, &select, &[], &[]),
                    );
                    if let (Ok(mut old_cols), Ok(mut new_cols)) = described {
                        for (i, a) in old_view.col_aliases.iter().enumerate() {
                            if let Some(c) = old_cols.get_mut(i) {
                                c.0 = a.clone();
                            }
                        }
                        for (i, a) in col_aliases.iter().enumerate() {
                            if let Some(c) = new_cols.get_mut(i) {
                                c.0 = a.clone();
                            }
                        }
                        if new_cols.len() < old_cols.len() {
                            return Err(exec_err(
                                "42P16",
                                "cannot drop columns from view".to_string(),
                            ));
                        }
                        for (idx, (oc, nc)) in old_cols.iter().zip(new_cols.iter()).enumerate() {
                            if oc.0 != nc.0 {
                                return Err(exec_err(
                                    "42P16",
                                    format!(
                                        "cannot change name of view column \"{}\" to \"{}\"",
                                        oc.0, nc.0
                                    ),
                                ));
                            }
                            if oc.1 != nc.1 {
                                return Err(exec_err(
                                    "42P16",
                                    format!("cannot change data type of view column \"{}\"", oc.0),
                                ));
                            }
                            // v2.21: collation comparison (42P16).
                            // Views defined before v2.21 carry no
                            // stored collations (all default).
                            let old_coll =
                                old_view.col_collations.get(idx).cloned().unwrap_or(None);
                            let new_coll = new_col_collations.get(idx).cloned().unwrap_or(None);
                            if old_coll != new_coll {
                                return Err(exec_err(
                                    "42P16",
                                    format!(
                                        "cannot change collation of view column \"{}\" from \"{}\" to \"{}\"",
                                        oc.0,
                                        crate::exec::collate::CollState::display(&old_coll),
                                        crate::exec::collate::CollState::display(&new_coll)
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    // v1.97: PG19 createas.c — more column names than the query
    // produces is a syntax error ("too many column names were
    // specified", 42601). Lenient when the output shape cannot be
    // described (the scan-time checks still apply).
    if !col_aliases.is_empty() {
        if let Ok(cols) = describe_select(eng, ctx.snap, ctx.own, ctx.session, &select, &[], &[]) {
            if col_aliases.len() > cols.len() {
                return Err(exec_err(
                    "42601",
                    "too many column names were specified".to_string(),
                ));
            }
        }
    }
    let mut deps = Vec::new();
    collect_table_refs(&select, &mut deps);
    // v2.65: a nextval('seq') in the query is a dependency too
    // (PG records it; a view over a temporary sequence is itself
    // temporary — create_view's v13_temp).
    {
        fn seq_refs(e: &Expr, deps: &mut Vec<String>) {
            match e {
                Expr::Func { name, args } => {
                    if name == "nextval" {
                        if let Some(Expr::Literal(Literal::Text(s))) = args.first() {
                            let leaf = s
                                .rsplit('.')
                                .next()
                                .unwrap_or(s.as_ref())
                                .trim_matches('"')
                                .to_string();
                            if !deps.contains(&leaf) {
                                deps.push(leaf);
                            }
                        }
                    }
                    for a in args {
                        seq_refs(a, deps);
                    }
                }
                Expr::Arith { left, right, .. }
                | Expr::Cmp { left, right, .. }
                | Expr::And(left, right)
                | Expr::Or(left, right) => {
                    seq_refs(left, deps);
                    seq_refs(right, deps);
                }
                Expr::Cast { expr, .. } | Expr::CastNamed { expr, .. } => seq_refs(expr, deps),
                _ => {}
            }
        }
        fn walk_sel(sel: &SelectStmt, deps: &mut Vec<String>) {
            for item in &sel.items {
                if let SelectItem::Expr { expr, .. } = item {
                    seq_refs(expr, deps);
                }
            }
            if let Some(w) = &sel.where_ {
                seq_refs(w, deps);
            }
            for cte in &sel.with {
                match &cte.body {
                    CteBody::Simple(s) => walk_sel(s, deps),
                    CteBody::Union { left, right, .. } => {
                        walk_sel(left, deps);
                        walk_sel(right, deps);
                    }
                    CteBody::Dml(_) => {}
                }
            }
            if let Some(so) = &sel.set_op {
                walk_sel(&so.left, deps);
                for br in &so.chain {
                    walk_sel(&br.right, deps);
                }
            }
        }
        walk_sel(&select, &mut deps);
    }
    // v2.18: collect_table_refs cannot tell a CTE name from a
    // relation name (it is a purely syntactic walk in the parser):
    // a view query's WITH names are bindings, not dependencies.
    // Drop them from the dep list (they would otherwise fail the
    // existence check below — "relation \"t\" does not exist" for
    // CREATE VIEW ... AS WITH t AS (...) SELECT * FROM t — and
    // pollute DROP ... CASCADE dependency tracking).
    {
        fn cte_names(sel: &SelectStmt, out: &mut std::collections::HashSet<String>) {
            for c in &sel.with {
                out.insert(c.name.clone());
                match &c.body {
                    CteBody::Simple(body) => cte_names(body, out),
                    CteBody::Union { left, right, .. } => {
                        cte_names(left, out);
                        cte_names(right, out);
                    }
                    CteBody::Dml(_) => {}
                }
            }
            fn from_ctes(item: &FromItem, out: &mut std::collections::HashSet<String>) {
                match item {
                    FromItem::Derived { sub, .. } => cte_names(sub, out),
                    FromItem::Join { left, right, .. } => {
                        from_ctes(left, out);
                        from_ctes(right, out);
                    }
                    _ => {}
                }
            }
            for item in &sel.from {
                from_ctes(item, &mut *out);
            }
        }
        let mut names = std::collections::HashSet::new();
        cte_names(&select, &mut names);
        if !names.is_empty() {
            deps.retain(|d| !names.contains(d));
        }
    }
    // Every referenced relation must exist (as a table or view).
    // v2.18: a sequence is also a legal view source in PG19.
    // v2.33: the virtual catalog relations the FROM source builder
    // serves (join.rs) are legal view sources too — the stats_import
    // suite's scaffolding views read pg_stats / pg_statistic /
    // pg_stats_ext(_exprs) through CREATE VIEW.
    for d in &deps {
        let is_table = eng
            .db
            .find_table(d, ctx.snap, &ctx.all_xids, ctx.session)
            .is_some();
        let is_view = eng.db.find_view(d, ctx.snap, ctx.own).is_some();
        let is_seq = eng.db.sequences.contains_key(d.as_str());
        let is_virtual = matches!(
            virt_catalog_name(d),
            "pg_aios"
                | "pg_attribute"
                | "pg_auth_members"
                | "pg_authid"
                | "pg_backend_memory_contexts"
                | "pg_class"
                | "pg_collation"
                | "pg_constraint"
                | "pg_database"
                | "pg_default_acl"
                | "pg_index"
                | "pg_indexes"
                | "pg_inherits"
                | "pg_largeobject"
                | "pg_largeobject_metadata"
                | "pg_locks"
                | "pg_namespace"
                | "pg_policies"
                | "pg_policy"
                | "pg_publication"
                | "pg_publication_namespace"
                | "pg_publication_rel"
                | "pg_publication_sequences"
                | "pg_publication_tables"
                | "pg_rewrite"
                | "pg_roles"
                | "pg_rules"
                | "pg_sequences"
                | "pg_shdepend"
                | "pg_depend"
                | "pg_shmem_allocations"
                | "pg_stat_activity"
                | "pg_statistic"
                | "pg_statistic_ext"
                | "pg_statistic_ext_data"
                | "pg_stats"
                | "pg_stats_ext"
                | "pg_stats_ext_exprs"
                | "pg_trigger"
                | "pg_user"
        );
        // v2.34: the pg_stat_* monitoring views + pg_settings are
        // virtual too (pgstat.rs).
        let is_virtual = is_virtual || is_pgstat_view(virt_catalog_name(d));
        if !is_table && !is_view && !is_seq && !is_virtual {
            return Err(exec_err(
                "42P01",
                format!("relation \"{}\" does not exist", d),
            ));
        }
    }
    // v1.96 finishing pass: PG19 — materialized views must not
    // use temporary objects (the matview outlives the session).
    if matview {
        for d in &deps {
            if eng.db.is_temp_table(ctx.session, d) {
                return Err(exec_err(
                    "0A000",
                    "materialized views must not use temporary objects".to_string(),
                ));
            }
        }
    }
    // v2.35 (PG19 view.c DefineView +
    // RangeVarAdjustRelationPersistence): a plain view whose
    // query uses a temporary object silently becomes a temporary
    // view — unless its name carries an explicit schema other
    // than pg_temp, which is 42P16.
    if !matview {
        if let Some((schema, _)) = name.rsplit_once('.') {
            if schema != "pg_temp" && deps.iter().any(|d| eng.db.is_temp_table(ctx.session, d)) {
                return Err(exec_err(
                    "42P16",
                    "cannot create temporary relation in non-temporary schema".to_string(),
                ));
            }
        }
    }
    // v1.96 finishing pass: a materialized view created WITH DATA
    // is populated at creation in PG19 — the query runs now and
    // its errors (division by zero, bad casts, ...) fail the
    // CREATE. The engine computes matview rows lazily at scan
    // time, so this is a validation execution only.
    if matview && with_data {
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
        run_select(&mut q, &select, &[])?;
    }
    // v2.14: OR REPLACE VIEW keeps the old view's triggers (PG19:
    // triggers are independent catalog objects bound to the relation).
    let kept_triggers = if existing {
        eng.db
            .find_view(name, ctx.snap, ctx.own)
            .map(|v| v.triggers.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // v2.18: same keep-across-replace for column ACL + defaults.
    let (kept_col_acl, kept_col_defaults) = if existing {
        eng.db
            .find_view(name, ctx.snap, ctx.own)
            .map(|v| (v.col_acl.clone(), v.col_defaults.clone()))
            .unwrap_or_default()
    } else {
        (Vec::new(), Vec::new())
    };
    // v2.65: capture the eref snapshot (creation-time columns of
    // every table/view dependency) BEFORE `deps` moves into the
    // ViewDef below.
    let eref_snap: Vec<(String, Vec<(i32, String, ColType)>)> = {
        let mut snap_entries: Vec<(String, Vec<(i32, String, ColType)>)> = Vec::new();
        for d in &deps {
            if let Some(t) = eng.db.find_table(d, ctx.snap, &ctx.all_xids, ctx.session) {
                let cols: Vec<(i32, String, ColType)> = t
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, (n, ct))| {
                        (
                            t.attnums.get(i).copied().unwrap_or((i + 1) as i16) as i32,
                            n.clone(),
                            ct.clone(),
                        )
                    })
                    .collect();
                snap_entries.push((d.clone(), cols));
            } else if eng.db.find_view(d, ctx.snap, ctx.own).is_some() {
                // v2.65: mutually-recursive views (lock.sql's
                // lock_view2 <-> lock_view3 pair, made recursive by
                // CREATE OR REPLACE) make the describe below recurse
                // forever; PG stores such views fine and only
                // errors when they are expanded. Skip the snapshot
                // entry for a dep whose dependency closure cycles.
                if view_dep_closure_cycles(&eng.db, d) {
                    continue;
                }
                if let Ok(cols) =
                    crate::exec::viewdml::view_columns_of_db(eng, ctx.snap, ctx.own, ctx.session, d)
                {
                    let cols: Vec<(i32, String, ColType)> = cols
                        .into_iter()
                        .enumerate()
                        .map(|(i, (n, ct))| ((i + 1) as i32, n, ct))
                        .collect();
                    snap_entries.push((d.clone(), cols));
                }
            }
        }
        snap_entries
    };
    if existing {
        // OR REPLACE: drop the old definition first (same statement).
        drop_view_internal(eng, ctx, name)?;
    }
    let def = ViewDef {
        query: query.to_string(),
        col_aliases: col_aliases.to_vec(),
        deps,
        created_xmin: ctx.write_xid,
        dropped_xmax: 0,
        // v0.11: the creating role owns the view.
        owner: ctx.role.to_string(),
        security_invoker,
        check_option,
        acl: Vec::new(),
        matview,
        populated: with_data || !matview,
        triggers: kept_triggers,
        // v2.18: OR REPLACE keeps the existing view's column ACL
        // and defaults (PG preserves pg_attribute defaults across
        // CREATE OR REPLACE VIEW when columns are compatible).
        col_acl: kept_col_acl,
        col_defaults: kept_col_defaults,
        // v2.21: output collations (runtime-only, not WAL-logged).
        col_collations: new_col_collations,
    };
    // v2.55 finisher: store under the canonical key — the dotted
    // name when qualified, `schema.name` for a bare name created in
    // a non-public schema, the bare name for public (mirroring the
    // table key model). Before this, every view shared the bare key,
    // so same-leaf views in different schemas collided in one
    // version list and find_view returned whichever came first.
    let vkey = if name.contains('.') || target_schema == "public" {
        name.to_string()
    } else {
        format!("{}.{}", target_schema, name)
    };
    eng.db.views.entry(vkey.clone()).or_default().push(def);
    // v2.65: record the explicitly-set reloptions (pg_class) and
    // the creation-time eref snapshot (pg_get_viewdef). Both are
    // runtime-only registries on Database; CREATE OR REPLACE
    // resets them wholesale, like PG's reloptions replacement.
    if reloptions.is_empty() {
        eng.db.view_reloptions.remove(&vkey);
    } else {
        eng.db
            .view_reloptions
            .insert(vkey.clone(), reloptions.to_vec());
    }
    eng.db.view_erefs.insert(vkey.clone(), eref_snap);
    note_obj_schema(eng, ctx, &vkey, name);
    ctx.writes.push(WriteOp::CreateView { name: vkey });
    Ok(ExecResult::Command {
        tag: if matview {
            "CREATE MATERIALIZED VIEW".to_string()
        } else {
            "CREATE VIEW".to_string()
        },
    })
}

pub(crate) fn exec_drop_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    names: &[String],
    if_exists: bool,
    cascade: bool,
) -> Result<ExecResult, ExecError> {
    for name in names {
        // v0.11: only the owner (or a superuser) may drop a view.
        require_view_owner(eng, ctx, name)?;
        let exists = eng.db.find_view(name, ctx.snap, ctx.own).is_some();
        if !exists {
            if if_exists {
                continue;
            }
            return Err(exec_err(
                "42P01",
                format!("view \"{}\" does not exist", name),
            ));
        }
        // Other views depending on this one.
        let mut dependents: Vec<String> = Vec::new();
        for (vname, vs) in &eng.db.views {
            if vname == name {
                continue;
            }
            if vs.iter().any(|v| {
                crate::storage::view_visible(v, ctx.snap, ctx.own)
                    && v.deps.iter().any(|d| d == name)
            }) {
                dependents.push(vname.clone());
            }
        }
        if !dependents.is_empty() && !cascade {
            return Err(exec_err(
                "2BP01",
                format!(
                    "cannot drop view {} because view {} depends on it",
                    name, dependents[0]
                ),
            ));
        }
        // v2.37: policies whose quals reference this view are
        // dependencies too (PG19 pg_depend): RESTRICT fails, CASCADE
        // drops the policies with the view.
        let pol_refs = crate::exec::policies_referencing_rel(eng, ctx, name);
        if !pol_refs.is_empty() && !cascade {
            let (t, p) = &pol_refs[0];
            return Err(exec_err(
                "2BP01",
                format!(
                    "cannot drop view {} because policy {} on table {} depends on it",
                    name, p, t
                ),
            ));
        }
        for (t, p) in &pol_refs {
            crate::exec::drop_policy_internal(eng, ctx, t, p)?;
        }
        for dep in &dependents {
            drop_view_internal(eng, ctx, dep)?;
        }
        drop_view_internal(eng, ctx, name)?;
    }
    Ok(ExecResult::Command {
        tag: "DROP VIEW".to_string(),
    })
}

/// Drop a view by name, logging WriteOp::DropView. Used by DROP VIEW and
/// by CASCADE paths from DROP TABLE / DROP COLUMN.
/// v2.14: mutate a view's trigger list in place (transactional via
/// WriteOp::ViewTriggers; durable via WalRecord::AlterViewTriggers
/// and checkpoint v29). Returns the previous list.
pub(crate) fn mutate_view_triggers(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    new_triggers: Vec<crate::sql::TriggerDef>,
) -> Result<Vec<crate::sql::TriggerDef>, ExecError> {
    let prev = eng
        .db
        .find_view(name, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .triggers
        .clone();
    eng.db
        .find_view_mut(name, ctx.snap, ctx.own)
        .expect("view still present")
        .triggers = new_triggers;
    ctx.writes.push(WriteOp::ViewTriggers {
        name: name.to_string(),
        prev_triggers: prev.clone(),
    });
    Ok(prev)
}

/// v2.14: the triggers stored on a view (empty when the relation is
/// a table or does not exist).
pub(crate) fn view_triggers(
    eng: &Engine,
    ctx: &StmtCtx,
    name: &str,
) -> Vec<crate::sql::TriggerDef> {
    eng.db
        .find_view(name, ctx.snap, ctx.own)
        .map(|v| v.triggers.clone())
        .unwrap_or_default()
}

pub(crate) fn drop_view_internal(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
) -> Result<(), ExecError> {
    // v2.55 finisher: resolve the storage key BEFORE marking the
    // version dropped — a version dropped by `own` is invisible to
    // the resolver, so resolving after the mark misses the real key
    // and falls through to the unique-suffix fallback, recording
    // some other schema's same-leaf view (whose WAL DropView record
    // then converts as not-won and the real drop is never logged:
    // the view resurrects on WAL replay).
    let vkey = eng
        .db
        .resolve_view_key(name, ctx.snap, ctx.own)
        .unwrap_or_else(|| name.to_string());
    let snapshot = eng
        .db
        .find_view(name, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("view \"{}\" does not exist", name)))?
        .clone();
    eng.db
        .find_view_mut(name, ctx.snap, ctx.own)
        .expect("view still present")
        .dropped_xmax = ctx.own;
    ctx.writes.push(WriteOp::DropView {
        name: vkey.clone(),
        view: snapshot,
    });
    // v2.65: the runtime reloptions / eref registries die with the
    // view (they are keyed by storage key, like the def itself).
    eng.db.view_reloptions.remove(&vkey);
    eng.db.view_erefs.remove(&vkey);
    forget_obj_schema(eng, ctx, &vkey);
    // v2.19: the view's rules die with it.
    crate::exec::rules::clear_rules(ctx, eng, name);
    Ok(())
}

/// v1.96: REFRESH MATERIALIZED VIEW — re-materialize (the engine
/// evaluates views at read time, so this just flips `populated`).
pub(crate) fn exec_refresh_matview(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    with_data: bool,
    concurrently: bool,
) -> Result<ExecResult, ExecError> {
    let v = eng
        .db
        .find_view(name, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", name)))?
        .clone();
    if !v.matview {
        return Err(exec_err(
            "42809",
            format!("\"{}\" is not a materialized view", name),
        ));
    }
    // v1.96 finishing pass: PG19 REFRESH option guards
    // (matview.c): CONCURRENTLY conflicts with WITH NO DATA, and
    // requires a unique, non-partial index on the matview.
    if concurrently && !with_data {
        return Err(exec_err(
            "0A000",
            "REFRESH options CONCURRENTLY and WITH NO DATA cannot be used together".to_string(),
        ));
    }
    if concurrently {
        let has_unique = eng.db.indexes.values().any(|ix| {
            ix.def.table == name
                && ix.def.unique
                && ix.def.predicate.is_none()
                && ix.def.exprs.iter().all(|e| e.is_none())
                && crate::storage::index_visible(&ix.def, ctx.snap, &[ctx.own])
        });
        if !has_unique {
            return Err(exec_err(
                "0A000",
                format!("cannot refresh materialized view \"{}\" concurrently", name),
            ));
        }
    }
    let closure = crate::storage::role_closure(&eng.db, ctx.role, ctx.snap, ctx.own);
    let ok = v.owner == ctx.role
        || crate::storage::is_superuser_snap(&eng.db, ctx.role, ctx.snap, ctx.own)
        || closure.iter().any(|r| r == "pg_maintain")
        // v1.96: an explicit MAINTAIN grant on the matview itself.
        || v.acl.iter().any(|e| {
            e.privs & 512 != 0
                && (e.role == "public" || closure.iter().any(|n| n == &e.role))
        });
    if !ok {
        return Err(exec_err(
            "42501",
            format!(
                "permission denied: must be owner of materialized view \"{}\"",
                name
            ),
        ));
    }
    // v1.96 finishing pass: PG19 REFRESH WITH DATA actually
    // populates the matview — the query runs now and its errors
    // fail the REFRESH. The engine computes matview rows lazily
    // at scan time, so this is a validation execution only.
    if with_data {
        let stmt = parse_statement(&v.query).map_err(sql_err)?;
        let select = match stmt {
            Stmt::Select(s) => s,
            _ => {
                return Err(exec_err(
                    "42601",
                    "materialized view query must be a SELECT".to_string(),
                ));
            }
        };
        let mut lock_ids: Vec<(String, u64)> = Vec::new();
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
        run_select(&mut q, &select, &[])?;
    }
    let prev_acl = v.acl.clone();
    let prev_populated = v.populated;
    let live = eng
        .db
        .find_view_mut(name, ctx.snap, ctx.own)
        .expect("visible");
    live.populated = with_data;
    ctx.writes.push(WriteOp::ViewState {
        name: name.to_string(),
        prev_acl,
        prev_populated,
        prev_owner: String::new(),
        prev_col_acl: v.col_acl.clone(),
        prev_col_defaults: v.col_defaults.clone(),
    });
    Ok(ExecResult::Command {
        tag: "REFRESH MATERIALIZED VIEW".to_string(),
    })
}

// ============================================================================
// v1.97: dependent view definition rewriting for RENAME COLUMN.
//
// PG19 stores view query trees with attnum-based Vars, so renaming a
// column automatically rewrites every dependent view (ruleutils
// deparses the new name). This engine stores raw query TEXT, so the
// equivalent is a token-level rewrite of the stored text: qualified
// references (`qual.old`, `schema.qual.old`) whose qualifier names
// the renamed relation (or one of its FROM aliases), plus bare
// references when no other FROM relation of the view exposes a
// column with the same name (a valid view cannot bind a bare name
// ambiguously in one scope). The rewrite is verified by re-parsing;
// a dependent view whose references the rewrite provably did not
// cover keeps the pre-v1.97 2BP01 refusal rather than breaking
// silently. Documented narrowings (scope.md): FROM column-alias
// lists on the renamed relation, JOIN ... USING (old), and CTE
// shadowing of the relation name are treated as unrewritable.
// ============================================================================

/// Output column names of a view (query-derived, overlaid with the
/// view's explicit column aliases), via the describe machinery —
/// no rows are executed.
pub(crate) fn view_output_names(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &crate::storage::ViewDef,
) -> Result<Vec<String>, ExecError> {
    let stmt = parse_statement(&view.query).map_err(sql_err)?;
    let select = match stmt {
        Stmt::Select(s) => s,
        _ => return Err(exec_err("42601", "view query must be a SELECT".to_string())),
    };
    let cols = describe_select(eng, &ctx.snap, ctx.own, ctx.session, &select, &[], &[])?;
    Ok(cols
        .into_iter()
        .enumerate()
        .map(|(i, (cn, _))| view.col_aliases.get(i).cloned().unwrap_or(cn))
        .collect())
}

/// v2.18: mutate a view's definition in place (same DropView +
/// CreateView write-op pattern as replace_view_def).
pub(crate) fn mutate_view_def(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    f: impl FnOnce(&mut ViewDef),
) -> Result<(), ExecError> {
    let mut def = eng
        .db
        .find_view(name, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("view \"{}\" does not exist", name)))?
        .clone();
    f(&mut def);
    // v2.55 finisher: re-store under the view's resolved storage
    // key, not the written spelling.
    let vkey = eng
        .db
        .resolve_view_key(name, ctx.snap, ctx.own)
        .unwrap_or_else(|| name.to_string());
    // v2.65: the runtime reloptions / eref registries belong to
    // the view's identity, not its def version — an in-place
    // mutation (owner, options, ...) must not drop them.
    let saved_reloptions = eng.db.view_reloptions.get(&vkey).cloned();
    let saved_erefs = eng.db.view_erefs.get(&vkey).cloned();
    drop_view_internal(eng, ctx, name)?;
    def.created_xmin = ctx.write_xid;
    def.dropped_xmax = 0;
    eng.db.views.entry(vkey.clone()).or_default().push(def);
    if let Some(r) = saved_reloptions {
        eng.db.view_reloptions.insert(vkey.clone(), r);
    }
    if let Some(e) = saved_erefs {
        eng.db.view_erefs.insert(vkey.clone(), e);
    }
    ctx.writes.push(WriteOp::CreateView { name: vkey });
    Ok(())
}

/// v2.37: ALTER VIEW ... OWNER TO (PG19: only the current owner or
/// a superuser may do this; the new owner must exist, 42704).
pub(crate) fn exec_alter_view_owner_to(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    new_owner: &str,
) -> Result<ExecResult, ExecError> {
    require_view_owner(eng, ctx, name)?;
    if eng.db.find_role(new_owner, ctx.snap, ctx.own).is_none() {
        return Err(exec_err(
            "42704",
            format!("role \"{}\" does not exist", new_owner),
        ));
    }
    mutate_view_def(eng, ctx, name, |d| d.owner = new_owner.to_string())?;
    Ok(ExecResult::Command {
        tag: "ALTER VIEW".to_string(),
    })
}

/// v2.65: PG19 restrict_nonsystem_relation_kind enforcement
/// (rewriteHandler.c ApplyRetrieveRule): expanding a non-system
/// view while the GUC lists "view" fails 55000. The GUC value
/// reaches the executor through the per-statement settings
/// snapshot (rls::installed_guc). This engine's stored views are
/// all non-system (system views are virtual catalogs, never
/// stored), so every stored-view expansion is in scope.
pub(crate) fn check_view_access_restricted(name: &str) -> Result<(), ExecError> {
    if let Some(v) = crate::exec::rls::installed_guc("restrict_nonsystem_relation_kind") {
        if v.split(',').any(|t| t.trim().eq_ignore_ascii_case("view")) {
            let leaf = name.rsplit('.').next().unwrap_or(name);
            return Err(exec_err(
                "55000",
                format!("access to non-system view \"{}\" is restricted", leaf),
            ));
        }
    }
    Ok(())
}

/// v2.65: record an explicitly-set view reloption (pg_class
/// fidelity) in the runtime registry, keyed by storage key.
fn set_view_reloption(eng: &mut Engine, ctx: &StmtCtx, name: &str, opt: &str, val: &str) {
    let vkey = eng
        .db
        .resolve_view_key(name, ctx.snap, ctx.own)
        .unwrap_or_else(|| name.to_string());
    let entry = eng.db.view_reloptions.entry(vkey).or_default();
    if let Some(e) = entry.iter_mut().find(|(k, _)| k == opt) {
        e.1 = val.to_string();
    } else {
        entry.push((opt.to_string(), val.to_string()));
    }
}

/// v2.65: drop a view reloption from the runtime registry
/// (ALTER VIEW RESET).
fn reset_view_reloption(eng: &mut Engine, ctx: &StmtCtx, name: &str, opt: &str) {
    let vkey = eng
        .db
        .resolve_view_key(name, ctx.snap, ctx.own)
        .unwrap_or_else(|| name.to_string());
    if let Some(entry) = eng.db.view_reloptions.get_mut(&vkey) {
        entry.retain(|(k, _)| k != opt);
    }
}

/// v2.18: ALTER VIEW SET/RESET (reloptions) for the view options
/// this engine models (PG19 view.c: check_option, security_invoker;
/// security_barrier is accepted and carried as a no-op, matching
/// CREATE VIEW's treatment).
pub(crate) fn exec_alter_view_reloptions(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
) -> Result<ExecResult, ExecError> {
    require_view_owner(eng, ctx, name)?;
    for action in actions {
        match action {
            AlterAction::SetRelOptions { options } => {
                for (opt, val) in options {
                    match opt.as_str() {
                        "check_option" => {
                            let flavor = match val.to_ascii_lowercase().as_str() {
                                "local" => crate::storage::CheckOption::Local,
                                "cascaded" => crate::storage::CheckOption::Cascaded,
                                other => {
                                    return Err(exec_err(
                                        "22023",
                                        format!(
                                            "invalid value for view option \"check_option\": \"{}\"",
                                            other
                                        ),
                                    ));
                                }
                            };
                            mutate_view_def(eng, ctx, name, |d| d.check_option = flavor)?;
                        }
                        "security_invoker" => {
                            let on = matches!(
                                val.to_ascii_lowercase().as_str(),
                                "true" | "on" | "yes" | "1"
                            );
                            mutate_view_def(eng, ctx, name, |d| d.security_invoker = on)?;
                            // v2.65: pg_class.reloptions tracks the
                            // explicitly-set option.
                            set_view_reloption(
                                eng,
                                ctx,
                                name,
                                "security_invoker",
                                if on { "true" } else { "false" },
                            );
                        }
                        "security_barrier" => {
                            let on = matches!(
                                val.to_ascii_lowercase().as_str(),
                                "true" | "on" | "yes" | "1"
                            );
                            set_view_reloption(
                                eng,
                                ctx,
                                name,
                                "security_barrier",
                                if on { "true" } else { "false" },
                            );
                        }
                        other => {
                            return Err(exec_err(
                                "22023",
                                format!("unrecognized parameter \"{}\"", other),
                            ));
                        }
                    }
                }
            }
            AlterAction::ResetRelOptions { options } => {
                for opt in options {
                    match opt.as_str() {
                        "check_option" => {
                            mutate_view_def(eng, ctx, name, |d| {
                                d.check_option = crate::storage::CheckOption::None
                            })?;
                        }
                        "security_invoker" => {
                            mutate_view_def(eng, ctx, name, |d| d.security_invoker = false)?;
                            reset_view_reloption(eng, ctx, name, "security_invoker");
                        }
                        "security_barrier" => {
                            reset_view_reloption(eng, ctx, name, "security_barrier");
                        }
                        // v2.67: PG19's RESET path does not error
                        // on options the view kind does not know
                        // (the alter_table lock-levels section
                        // RESETs autovacuum_enabled on a view
                        // successfully; only SET validates).
                        _ => {}
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER VIEW".to_string(),
    })
}

/// v2.18: ALTER VIEW name ALTER COLUMN c SET/DROP DEFAULT
/// (PG19 stores view column defaults in pg_attrdef; they apply to
/// INSERT / MERGE-INSERT rows written through the view).
pub(crate) fn exec_alter_view_column_default(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    actions: &[AlterAction],
) -> Result<ExecResult, ExecError> {
    require_view_owner(eng, ctx, name)?;
    let cols = view_columns_of_db(eng, ctx.snap, ctx.own, ctx.session, name)?;
    let ncols = cols.len();
    for action in actions {
        let (col, val) = match action {
            AlterAction::AlterColumnSetDefault { name: c, default } => {
                (c.clone(), Some(default.clone()))
            }
            AlterAction::AlterColumnDropDefault { name: c } => (c.clone(), None),
            _ => unreachable!(),
        };
        let idx = cols.iter().position(|(n, _)| n == &col).ok_or_else(|| {
            exec_err(
                "42703",
                format!("column \"{}\" of relation \"{}\" does not exist", col, name),
            )
        })?;
        mutate_view_def(eng, ctx, name, |d| {
            if d.col_defaults.len() < ncols {
                d.col_defaults.resize(ncols, None);
            }
            d.col_defaults[idx] = val;
        })?;
    }
    Ok(ExecResult::Command {
        tag: "ALTER VIEW".to_string(),
    })
}

/// Replace a view's definition in place (new query text and/or new
/// column aliases), transactionally: the old version is dropped via
/// the standard DropView write op and the new one pushed with a
/// CreateView write op — the same pattern CREATE OR REPLACE VIEW
/// uses, so WAL replay and rollback see an ordinary replace.
pub(crate) fn replace_view_def(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    query: Option<String>,
    col_aliases: Option<Vec<String>>,
) -> Result<(), ExecError> {
    let old = eng
        .db
        .find_view(name, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("view \"{}\" does not exist", name)))?
        .clone();
    // v2.55 finisher: re-store under the resolved storage key.
    let vkey = eng
        .db
        .resolve_view_key(name, ctx.snap, ctx.own)
        .unwrap_or_else(|| name.to_string());
    // v2.65: preserve the runtime reloptions / eref registries
    // across the replace (rename-column and rename-rewrite paths
    // keep the view's identity; only CREATE OR REPLACE resets
    // them, and that goes through exec_create_view).
    let saved_reloptions = eng.db.view_reloptions.get(&vkey).cloned();
    let saved_erefs = eng.db.view_erefs.get(&vkey).cloned();
    drop_view_internal(eng, ctx, name)?;
    let mut def = old;
    if let Some(q) = query {
        def.query = q;
    }
    if let Some(a) = col_aliases {
        def.col_aliases = a;
    }
    def.created_xmin = ctx.write_xid;
    def.dropped_xmax = 0;
    eng.db.views.entry(vkey.clone()).or_default().push(def);
    if let Some(r) = saved_reloptions {
        eng.db.view_reloptions.insert(vkey.clone(), r);
    }
    if let Some(e) = saved_erefs {
        eng.db.view_erefs.insert(vkey.clone(), e);
    }
    ctx.writes.push(WriteOp::CreateView { name: vkey });
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
enum SqlTokKind {
    Ident,
    QIdent,
    Other,
    Punct,
}

#[derive(Clone, Debug)]
struct SqlTok {
    start: usize,
    end: usize,
    kind: SqlTokKind,
    /// Normalized (lowercased) text for Ident; raw inner text for
    /// QIdent; the literal characters for Punct.
    text: String,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}
fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// Tokenize SQL text into significant tokens (whitespace and
/// comments are skipped; string/dollar-quoted literals become
/// opaque Other tokens). Byte ranges refer to the original text so
/// replacements can be spliced without disturbing anything else.
fn scan_sql_tokens(text: &str) -> Vec<SqlTok> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        // Whitespace.
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment.
        if c == b'-' && i + 1 < b.len() && b[i + 1] == b'-' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment (PG nests).
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < b.len() && b[i] == b'*' && b[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // String literal ('' doubling; backslash escapes when the
        // quote is E-prefixed).
        if c == b'\'' {
            let e_prefixed = i > 0
                && (b[i - 1] == b'e' || b[i - 1] == b'E')
                && (i < 2 || !is_ident_char(b[i - 2]));
            let start = i;
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && e_prefixed {
                    i += 2;
                    continue;
                }
                if b[i] == b'\'' {
                    if i + 1 < b.len() && b[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(SqlTok {
                start,
                end: i,
                kind: SqlTokKind::Other,
                text: String::new(),
            });
            continue;
        }
        // Dollar-quoted string: $tag$ ... $tag$.
        if c == b'$' {
            let mut j = i + 1;
            while j < b.len() && (is_ident_char(b[j]) && b[j] != b'$') {
                j += 1;
            }
            if j < b.len() && b[j] == b'$' && (j == i + 1 || is_ident_start(b[i + 1])) {
                let delim = &text[i..=j];
                let start = i;
                i = j + 1;
                match text[i..].find(delim) {
                    Some(pos) => i += pos + delim.len(),
                    None => i = b.len(),
                }
                out.push(SqlTok {
                    start,
                    end: i,
                    kind: SqlTokKind::Other,
                    text: String::new(),
                });
                continue;
            }
            // Not a dollar quote: fall through to punctuation.
            out.push(SqlTok {
                start: i,
                end: i + 1,
                kind: SqlTokKind::Punct,
                text: "$".to_string(),
            });
            i += 1;
            continue;
        }
        // Quoted identifier.
        if c == b'"' {
            let start = i;
            i += 1;
            let mut inner = String::new();
            while i < b.len() {
                if b[i] == b'"' {
                    if i + 1 < b.len() && b[i + 1] == b'"' {
                        inner.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                inner.push(b[i] as char);
                i += 1;
            }
            out.push(SqlTok {
                start,
                end: i,
                kind: SqlTokKind::QIdent,
                text: inner,
            });
            continue;
        }
        // Bare identifier / keyword.
        if is_ident_start(c) {
            let start = i;
            while i < b.len() && is_ident_char(b[i]) {
                i += 1;
            }
            out.push(SqlTok {
                start,
                end: i,
                kind: SqlTokKind::Ident,
                text: text[start..i].to_ascii_lowercase(),
            });
            continue;
        }
        // Number or other run: consume to the next delimiter-ish byte
        // as one opaque token (numbers never match a column name).
        if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                i += 1;
            }
            out.push(SqlTok {
                start,
                end: i,
                kind: SqlTokKind::Other,
                text: String::new(),
            });
            continue;
        }
        // Single punctuation byte.
        out.push(SqlTok {
            start: i,
            end: i + 1,
            kind: SqlTokKind::Punct,
            text: (c as char).to_string(),
        });
        i += 1;
    }
    out
}

const RENAME_BARE_STOPWORDS: &[&str] = &[
    "select",
    "from",
    "where",
    "group",
    "order",
    "limit",
    "offset",
    "union",
    "intersect",
    "except",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "natural",
    "on",
    "as",
    "and",
    "or",
    "not",
    "null",
    "true",
    "false",
    "case",
    "when",
    "then",
    "else",
    "end",
    "in",
    "is",
    "like",
    "between",
    "exists",
    "distinct",
    "all",
    "any",
    "some",
    "asc",
    "desc",
    "by",
    "having",
    "using",
    "values",
    "into",
    "insert",
    "update",
    "delete",
    "set",
    "table",
    "view",
    "with",
    "recursive",
    "lateral",
    "only",
    "returning",
    "window",
    "fetch",
    "first",
    "next",
    "rows",
    "row",
    "ties",
    "percent",
    "collate",
];

fn ident_replacement(new: &str, was_quoted: bool) -> String {
    let simple = !new.is_empty()
        && new
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !new.as_bytes()[0].is_ascii_digit();
    if was_quoted || !simple {
        format!("\"{}\"", new.replace('"', "\"\""))
    } else {
        new.to_string()
    }
}

/// Splice `old` -> `new` column references for relation `rel` into
/// `text`. `qualifiers` are the names that may qualify a reference
/// to `rel` (its name and FROM aliases). When `bare_ok` is false,
/// only qualified references are rewritten. Returns the new text
/// (unchanged when nothing matched).
fn rewrite_query_text(
    text: &str,
    old: &str,
    new: &str,
    qualifiers: &[String],
    bare_ok: bool,
) -> String {
    let toks = scan_sql_tokens(text);
    let is_old = |t: &SqlTok| -> bool {
        (t.kind == SqlTokKind::Ident && t.text == old)
            || (t.kind == SqlTokKind::QIdent && t.text == old)
    };
    let tok_is = |idx: usize, s: &str| -> bool {
        toks.get(idx).is_some_and(|t| {
            (t.kind == SqlTokKind::Ident && t.text == s)
                || (t.kind == SqlTokKind::Punct && t.text == s)
        })
    };
    let mut repl: Vec<(usize, usize, String)> = Vec::new();
    for i in 0..toks.len() {
        if !is_old(&toks[i]) {
            continue;
        }
        let prev_dot = i >= 1 && tok_is(i - 1, ".");
        if prev_dot {
            // Qualified reference: the qualifier is the token before
            // the dot (or the middle token of schema.qual.col).
            let qual = if i >= 4 && tok_is(i - 3, ".") {
                Some(toks[i - 2].text.clone())
            } else if i >= 2 {
                Some(toks[i - 2].text.clone())
            } else {
                None
            };
            match qual {
                Some(q) if qualifiers.iter().any(|x| x == &q) => {
                    repl.push((
                        toks[i].start,
                        toks[i].end,
                        ident_replacement(new, toks[i].kind == SqlTokKind::QIdent),
                    ));
                }
                _ => {}
            }
            continue;
        }
        // A name followed by '.' is a qualifier itself, not a column.
        if i + 1 < toks.len() && tok_is(i + 1, ".") {
            continue;
        }
        if !bare_ok {
            continue;
        }
        if RENAME_BARE_STOPWORDS.contains(&old) {
            continue;
        }
        // Alias definition after AS.
        if i >= 1 && tok_is(i - 1, "as") {
            continue;
        }
        // Function call: name immediately followed by '('.
        if i + 1 < toks.len() && tok_is(i + 1, "(") {
            continue;
        }
        // Table-name position after FROM / JOIN / INTO / UPDATE.
        if i >= 1
            && (tok_is(i - 1, "from")
                || tok_is(i - 1, "join")
                || tok_is(i - 1, "into")
                || tok_is(i - 1, "update"))
        {
            continue;
        }
        repl.push((
            toks[i].start,
            toks[i].end,
            ident_replacement(new, toks[i].kind == SqlTokKind::QIdent),
        ));
    }
    if repl.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    for (s, e, r) in repl {
        out.push_str(&text[pos..s]);
        out.push_str(&r);
        pos = e;
    }
    out.push_str(&text[pos..]);
    out
}

/// Collect (relation, alias) pairs for every FROM item in a select,
/// recursing into joins, derived subqueries and CTE bodies.
fn collect_from_pairs(sel: &SelectStmt, out: &mut Vec<(String, Option<String>)>) {
    fn walk_from(item: &FromItem, out: &mut Vec<(String, Option<String>)>) {
        match item {
            FromItem::Table { name, alias, .. } => {
                let base = name.rsplit('.').next().unwrap_or(name).to_string();
                out.push((base, alias.clone()));
            }
            FromItem::Derived { sub, .. } => collect_from_pairs(sub, out),
            FromItem::Join { left, right, .. } => {
                walk_from(left, out);
                walk_from(right, out);
            }
            _ => {}
        }
    }
    for cte in &sel.with {
        match &cte.body {
            crate::sql::CteBody::Simple(s) => collect_from_pairs(s, out),
            crate::sql::CteBody::Union { left, right, .. } => {
                collect_from_pairs(left, out);
                collect_from_pairs(right, out);
            }
            crate::sql::CteBody::Dml(_) => {}
        }
    }
    if let Some(root) = &sel.set_op {
        collect_from_pairs(&root.left, out);
        for b in &root.chain {
            collect_from_pairs(&b.right, out);
        }
        return;
    }
    for item in &sel.from {
        walk_from(item, out);
    }
}

/// Whether any FROM item for `rel` carries an explicit column-alias
/// list (references then use the alias names, not the base names).
fn from_has_col_aliases(sel: &SelectStmt, rel: &str) -> bool {
    fn walk(item: &FromItem, rel: &str) -> bool {
        match item {
            FromItem::Table {
                name, col_aliases, ..
            } => name.rsplit('.').next().unwrap_or(name) == rel && !col_aliases.is_empty(),
            FromItem::Derived { sub, .. } => from_has_col_aliases(sub, rel),
            FromItem::Join { left, right, .. } => walk(left, rel) || walk(right, rel),
            _ => false,
        }
    }
    if let Some(root) = &sel.set_op {
        return from_has_col_aliases(&root.left, rel)
            || root
                .chain
                .iter()
                .any(|b| from_has_col_aliases(&b.right, rel));
    }
    sel.from.iter().any(|i| walk(i, rel))
}

/// Collect every column reference (qualifier, name) in a select,
/// recursing into CTE bodies, derived subqueries, join conditions
/// and set-operation branches.
fn select_col_refs(sel: &SelectStmt, out: &mut Vec<(Option<String>, String)>) {
    for cte in &sel.with {
        match &cte.body {
            crate::sql::CteBody::Simple(s) => select_col_refs(s, out),
            crate::sql::CteBody::Union { left, right, .. } => {
                select_col_refs(left, out);
                select_col_refs(right, out);
            }
            crate::sql::CteBody::Dml(_) => {}
        }
    }
    if let Some(root) = &sel.set_op {
        select_col_refs(&root.left, out);
        for b in &root.chain {
            select_col_refs(&b.right, out);
        }
        for t in &root.order_by {
            crate::sql::collect_col_refs(&t.expr, out);
        }
        return;
    }
    fn walk_from(item: &FromItem, out: &mut Vec<(Option<String>, String)>) {
        match item {
            FromItem::Derived { sub, .. } => select_col_refs(sub, out),
            FromItem::Join {
                left, right, on, ..
            } => {
                walk_from(left, out);
                walk_from(right, out);
                if let Some(e) = on {
                    crate::sql::collect_col_refs(e, out);
                }
            }
            FromItem::Function { args, .. } => {
                for a in args {
                    crate::sql::collect_col_refs(a, out);
                }
            }
            FromItem::Values { rows, .. } => {
                for r in rows {
                    for e in r {
                        crate::sql::collect_col_refs(e, out);
                    }
                }
            }
            FromItem::Table { .. } => {}
        }
    }
    for item in &sel.items {
        if let SelectItem::Expr { expr, .. } = item {
            crate::sql::collect_col_refs(expr, out);
        }
    }
    for item in &sel.from {
        walk_from(item, out);
    }
    if let Some(w) = &sel.where_ {
        crate::sql::collect_col_refs(w, out);
    }
    for g in &sel.group_by {
        for e in g {
            crate::sql::collect_col_refs(e, out);
        }
    }
    if let Some(h) = &sel.having {
        crate::sql::collect_col_refs(h, out);
    }
    for t in &sel.order_by {
        crate::sql::collect_col_refs(&t.expr, out);
    }
    for e in &sel.distinct_on {
        crate::sql::collect_col_refs(e, out);
    }
}

/// Does renaming `rel.old` -> `new` change this select's output
/// column name for that column? True when an unaliased target item
/// is the column itself, or a star expansion covers the relation,
/// and the view has no explicit column alias pinning that position
/// (checked by the caller against the view's col_aliases).
fn select_output_renamed(sel: &SelectStmt, qualifiers: &[String], old: &str) -> bool {
    let items_owner: &SelectStmt = match &sel.set_op {
        Some(root) => &root.left,
        None => sel,
    };
    for item in &items_owner.items {
        match item {
            SelectItem::CompositeStar(expr) => {
                let mut refs = Vec::new();
                crate::sql::collect_col_refs(expr, &mut refs);
                if refs.iter().any(|(_, n)| n == old) {
                    return true;
                }
            }
            SelectItem::All => return true,
            SelectItem::AllOf(q) => {
                if qualifiers.iter().any(|x| x == q) {
                    return true;
                }
            }
            SelectItem::Expr { expr, alias } => {
                if alias.is_some() {
                    continue;
                }
                if let Expr::Column { table, name } = expr {
                    if name == old {
                        match table {
                            None => return true,
                            Some(q) => {
                                if qualifiers.iter().any(|x| x == q) {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

struct ViewRenamePlan {
    new_query: Option<String>,
    output_renamed: bool,
    /// The view references rel.old in a way the rewrite could not
    /// cover; the caller must refuse the rename (2BP01).
    unrewritable: bool,
}

fn plan_view_rename(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &crate::storage::ViewDef,
    rel: &str,
    old: &str,
    new: &str,
) -> ViewRenamePlan {
    let fail = ViewRenamePlan {
        new_query: None,
        output_renamed: false,
        unrewritable: true,
    };
    let stmt = match parse_statement(&view.query) {
        Ok(s) => s,
        Err(_) => return fail,
    };
    let sel = match stmt {
        Stmt::Select(s) => s,
        _ => return fail,
    };
    // Qualifiers that may reference rel in this query.
    let mut pairs = Vec::new();
    collect_from_pairs(&sel, &mut pairs);
    let mut qualifiers: Vec<String> = Vec::new();
    for (t, a) in &pairs {
        if t == rel {
            qualifiers.push(a.clone().unwrap_or_else(|| t.clone()));
            if a.is_some() {
                // The bare table name does not qualify once aliased
                // in PG; keep only the alias. (The name was pushed
                // above only when there is no alias.)
            }
        }
    }
    if qualifiers.is_empty() {
        // rel is named in deps but not in the FROM walk (e.g. only
        // inside an expression subquery): be conservative — if the
        // query references `old` at all, treat as unrewritable.
        let mut refs = Vec::new();
        select_col_refs(&sel, &mut refs);
        if refs.iter().any(|(_, n)| n == old) {
            return fail;
        }
        return ViewRenamePlan {
            new_query: None,
            output_renamed: false,
            unrewritable: false,
        };
    }
    // JOIN ... USING (old) over rel cannot be expressed after a
    // one-sided rename in the text model.
    fn using_has_old(sel: &SelectStmt, rel: &str, old: &str) -> bool {
        fn subtree_has_rel(item: &FromItem, rel: &str) -> bool {
            match item {
                FromItem::Table { name, .. } => name.rsplit('.').next().unwrap_or(name) == rel,
                FromItem::Join { left, right, .. } => {
                    subtree_has_rel(left, rel) || subtree_has_rel(right, rel)
                }
                _ => false,
            }
        }
        fn walk(item: &FromItem, rel: &str, old: &str) -> bool {
            match item {
                FromItem::Join {
                    left, right, using, ..
                } => {
                    if using.iter().any(|u| u == old)
                        && (subtree_has_rel(left, rel) || subtree_has_rel(right, rel))
                    {
                        return true;
                    }
                    walk(left, rel, old) || walk(right, rel, old)
                }
                FromItem::Derived { sub, .. } => using_has_old(sub, rel, old),
                _ => false,
            }
        }
        if let Some(root) = &sel.set_op {
            return using_has_old(&root.left, rel, old)
                || root.chain.iter().any(|b| using_has_old(&b.right, rel, old));
        }
        sel.from.iter().any(|i| walk(i, rel, old))
    }
    // References to rel.old: qualified by one of rel's qualifiers,
    // or bare (decided below).
    let mut refs = Vec::new();
    select_col_refs(&sel, &mut refs);
    let qualified_ref = refs.iter().any(|(q, n)| {
        n == old
            && q.as_ref()
                .is_some_and(|q| qualifiers.iter().any(|x| x == q))
    });
    let bare_ref = refs.iter().any(|(q, n)| n == old && q.is_none());
    if !qualified_ref && !bare_ref {
        // No reference to the renamed column (a star expansion is
        // dynamic and needs no text change, but does rename the
        // output).
        return ViewRenamePlan {
            new_query: None,
            output_renamed: !view.col_aliases.iter().any(|a| a == old)
                && select_output_renamed(&sel, &qualifiers, old),
            unrewritable: false,
        };
    }
    if from_has_col_aliases(&sel, rel) || using_has_old(&sel, rel, old) {
        return fail;
    }
    // Bare references are safe only when no OTHER relation in the
    // view exposes a column named `old`.
    let bare_ok = if bare_ref {
        let mut ok = true;
        for d in &view.deps {
            if d == rel {
                continue;
            }
            if let Some(t) = eng.db.find_table(d, ctx.snap, &ctx.all_xids, ctx.session) {
                if t.columns.iter().any(|(cn, _)| cn == old) {
                    ok = false;
                }
            } else if let Some(dv) = eng.db.find_view(d, ctx.snap, ctx.own) {
                if let Ok(names) = view_output_names(eng, ctx, dv) {
                    if names.iter().any(|n| n == old) {
                        ok = false;
                    }
                } else {
                    ok = false;
                }
            } else {
                ok = false;
            }
        }
        ok
    } else {
        false
    };
    if bare_ref && !bare_ok && !qualified_ref {
        return fail;
    }
    let new_text = rewrite_query_text(&view.query, old, new, &qualifiers, bare_ok);
    if new_text == view.query {
        return fail;
    }
    // Verify by re-parsing: no qualified reference to rel.old may
    // remain; bare references may remain only when they provably
    // belong to another relation (bare_ok false but a qualified
    // reference was rewritten).
    let verify = parse_statement(&new_text);
    if let Ok(Stmt::Select(sel2)) = verify {
        let mut refs2 = Vec::new();
        select_col_refs(&sel2, &mut refs2);
        let qualified_left = refs2.iter().any(|(q, n)| {
            n == old
                && q.as_ref()
                    .is_some_and(|q| qualifiers.iter().any(|x| x == q))
        });
        if qualified_left {
            return fail;
        }
        let bare_left = refs2.iter().any(|(q, n)| n == old && q.is_none());
        if bare_left && bare_ok {
            return fail;
        }
    } else {
        return fail;
    }
    ViewRenamePlan {
        new_query: Some(new_text),
        output_renamed: !view.col_aliases.iter().any(|a| a == old)
            && select_output_renamed(&sel, &qualifiers, old),
        unrewritable: false,
    }
}

/// Rewrite every dependent view (transitively) for a column rename
/// `rel.old` -> `rel.new`. Errors 2BP01 with the historical message
/// when a dependent view cannot be rewritten safely.
pub(crate) fn rewrite_views_for_rename(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    rel: &str,
    old: &str,
    new: &str,
) -> Result<(), ExecError> {
    let mut queue: Vec<(String, String, String)> =
        vec![(rel.to_string(), old.to_string(), new.to_string())];
    let mut processed: Vec<(String, String)> = Vec::new();
    while let Some((r, o, n)) = queue.pop() {
        // Snapshot dependent view names first (rewriting mutates
        // the view map).
        let dependents: Vec<String> = eng
            .db
            .views
            .iter()
            .filter(|(vname, vs)| {
                vname.as_str() != r
                    && vs.iter().any(|v| {
                        crate::storage::view_visible(v, ctx.snap, ctx.own)
                            && v.deps.iter().any(|d| d == &r)
                    })
            })
            .map(|(vname, _)| vname.clone())
            .collect();
        for vname in dependents {
            if processed.contains(&(vname.clone(), o.clone())) {
                continue;
            }
            processed.push((vname.clone(), o.clone()));
            let view = match eng.db.find_view(&vname, ctx.snap, ctx.own) {
                Some(v) => v.clone(),
                None => continue,
            };
            let plan = plan_view_rename(eng, ctx, &view, &r, &o, &n);
            if plan.unrewritable {
                return Err(exec_err(
                    "2BP01",
                    format!(
                        "cannot rename column {} because view {} depends on table {}",
                        o, vname, r
                    ),
                ));
            }
            if let Some(nq) = plan.new_query {
                replace_view_def(eng, ctx, &vname, Some(nq), None)?;
                // v2.65: the dependent's stored query text now
                // names the column `n`; its eref snapshot base
                // names for relation `r` must follow, or stored
                // refs stop matching their attnos at deparse.
                let leaf = r.rsplit('.').next().unwrap_or(&r).to_string();
                if let Some(entries) = eng.db.view_erefs.get_mut(&vname) {
                    for (rel, cols) in entries.iter_mut() {
                        let rleaf = rel.rsplit('.').next().unwrap_or(rel);
                        if *rel == r || rleaf == leaf {
                            for (_, cn, _) in cols.iter_mut() {
                                if *cn == o {
                                    *cn = n.clone();
                                }
                            }
                        }
                    }
                }
            }
            if plan.output_renamed {
                queue.push((vname.clone(), o.clone(), n.clone()));
            }
        }
    }
    Ok(())
}

/// v1.97: ALTER VIEW / ALTER MATERIALIZED VIEW name RENAME COLUMN
/// (also reached from ALTER TABLE addressed at a view). The view's
/// output names are materialized into its column-alias list with
/// the one entry renamed; dependent views are rewritten as for a
/// table column rename.
pub(crate) fn exec_alter_view_rename_column(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    old: &str,
    new: &str,
) -> Result<ExecResult, ExecError> {
    exec_alter_view_rename_column_tag(eng, ctx, name, old, new, "ALTER VIEW")
}

pub(crate) fn exec_alter_view_rename_column_tag(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    old: &str,
    new: &str,
    tag: &str,
) -> Result<ExecResult, ExecError> {
    let view = eng
        .db
        .find_view(name, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("view \"{}\" does not exist", name)))?
        .clone();
    require_view_owner(eng, ctx, name)?;
    let names = view_output_names(eng, ctx, &view)?;
    let idx = names.iter().position(|n| n == old).ok_or_else(|| {
        exec_err(
            "42703",
            format!("column \"{}\" of relation \"{}\" does not exist", old, name),
        )
    })?;
    if names.iter().any(|n| n == new) {
        return Err(exec_err(
            "42701",
            format!("column \"{}\" of relation \"{}\" already exists", new, name),
        ));
    }
    let mut aliases = names;
    aliases[idx] = new.to_string();
    // Rewrite dependents first: if one cannot be rewritten the
    // statement fails before anything is replaced (the transaction
    // would roll back anyway, but fail-fast keeps the error path
    // identical to the table case).
    rewrite_views_for_rename(eng, ctx, name, old, new)?;
    replace_view_def(eng, ctx, name, None, Some(aliases))?;
    Ok(ExecResult::Command {
        tag: tag.to_string(),
    })
}
