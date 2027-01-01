// v1.78 mechanical split: moved verbatim from src/exec.rs (9074-10094).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// v0.8 indexes: DDL, unique enforcement, planner, EXPLAIN, ANALYZE
// ---------------------------------------------------------------------------

/// 23505 error constructor.
pub(crate) fn unique_violation_err(index: &str) -> ExecError {
    exec_err(
        "23505",
        format!(
            "duplicate key value violates unique constraint \"{}\"",
            index
        ),
    )
}

/// Statement-atomic UNIQUE check for INSERT: every candidate row is checked
/// against the indexes and against earlier rows of the same statement
/// before any version is pushed.
/// v2.07: violations on a currently-deferred UNIQUE/PK constraint are
/// queued for commit-time revalidation instead of erroring (the
/// caller passes the Engine so the deferred machinery can see them);
/// violations on immediate constraints still error at the statement.
pub(crate) fn check_insert_unique(
    eng: &mut Engine,
    table: &str,
    rows: &[Row],
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> Result<(), ExecError> {
    let db = &eng.db;
    // v0.22: temp tables have no backing indexes; their constraints are
    // checked by column positions with index key semantics.
    let uniques: Vec<(String, Vec<usize>, bool)> = if db.is_temp_table(session, table) {
        temp_unique_cols(db, table, snap, owns, session)
    } else {
        db.visible_indexes_for(table, snap, owns, session)
            .into_iter()
            .filter(|ix| ix.def.unique && ix.def.planner_usable)
            .map(|ix| {
                (
                    ix.def.name.clone(),
                    ix.def.cols.clone(),
                    ix.def.nulls_not_distinct,
                )
            })
            .collect()
    };
    // v2.05: `seen` tracks, per unique constraint, the keys of rows
    // already scanned in this statement's batch — a `BTreeSet<IndexKey>`
    // (ordered by the same `index_key_cmp` the real index trees use, so
    // cross-type equality like NUMERIC 1 == INT 1 still matches) gives
    // an O(log batch_len) membership check + insert per row. The
    // previous `rows[..i].iter().any(...)` rescanned every earlier row
    // of the batch for every row, making one multi-row INSERT's
    // in-batch duplicate check O(batch_len^2) — quadratic in the size
    // of a single INSERT statement, not just the table.
    let mut seen: Vec<BTreeSet<IndexKey>> = vec![BTreeSet::new(); uniques.len()];
    for values in rows {
        for ((cname, cols, nnd), seen_keys) in uniques.iter().zip(seen.iter_mut()) {
            let key = temp_key(cols, values);
            // v2.08: NULLs never conflict — unless the index is
            // NULLS NOT DISTINCT, where they compare equal.
            if !nnd && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue;
            }
            if !seen_keys.insert(key) {
                match unique_verdict(eng, snap, owns, session, table, cname) {
                    UniqueVerdict::Queued => continue,
                    UniqueVerdict::Immediate(name) => {
                        return Err(unique_violation_err(&name));
                    }
                }
            }
        }
        let violated = db.unique_violations_all(table, values, None, snap, owns, session);
        for name in violated {
            match unique_verdict(eng, snap, owns, session, table, &name) {
                UniqueVerdict::Queued => continue,
                UniqueVerdict::Immediate(n) => {
                    return Err(unique_violation_err(&n));
                }
            }
        }
    }
    // v2.25: a direct INSERT into a partition LEAF must also honour
    // unique indexes declared on its ancestors (PG's child indexes).
    // Intermediate (sub-partitioned) targets are excluded: their rows
    // route onward and the partitioned path checks the true leaves.
    {
        let is_leaf = db.find_table(table, snap, owns, session).is_some_and(|t| {
            t.partition
                .as_ref()
                .is_some_and(|p| p.parent.is_some() && !p.is_partitioned)
        });
        if is_leaf {
            let anc = ancestor_unique_indexes(db, table, snap, owns, session);
            if !anc.is_empty() {
                let rows_v: Vec<Vec<Value>> = rows.iter().map(|r| r[..].to_vec()).collect();
                check_leaf_ancestor_uniques(db, table, &rows_v, &anc, snap, owns, session)?;
            }
        }
    }
    // v2.31: WITHOUT OVERLAPS exclusion enforcement (scan-based;
    // the backing GiST index is catalog-only in this engine).
    {
        let batch: Vec<Vec<Value>> = rows.iter().map(|r| r[..].to_vec()).collect();
        check_without_overlaps_batch(eng, table, &batch, &[], snap, owns, session)?;
    }
    // v2.62: UNIQUE enforcement for expression indexes. These are
    // planner_usable=false (no tree is built), so the checks above
    // never see them and colliding expression keys inserted freely
    // (create_index func_index_heap: textcat(f1,f2) / (f1||f2)
    // collisions must 23505). Scan-based, like WITHOUT OVERLAPS.
    check_expr_unique_indexes(eng, table, rows, snap, owns, session)?;
    Ok(())
}

/// v2.62: scan-based UNIQUE check over the unique indexes on
/// `table` that carry at least one expression key. Keys are
/// evaluated per row (plain key columns read directly); a partial
/// index's predicate gates participation; NULL key parts exempt
/// the row unless NULLS NOT DISTINCT. Candidate rows are checked
/// against visible existing rows and against earlier candidates.
pub(crate) fn check_expr_unique_indexes(
    eng: &mut Engine,
    table: &str,
    rows: &[Row],
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> Result<(), ExecError> {
    let defs: Vec<IndexDef> = eng
        .db
        .visible_indexes_for(table, snap, owns, session)
        .into_iter()
        .filter(|ix| ix.def.unique && ix.def.exprs.iter().any(|e| e.is_some()))
        .map(|ix| ix.def.clone())
        .collect();
    if defs.is_empty() || rows.is_empty() {
        return Ok(());
    }
    let Some(tbl) = eng.db.find_table(table, snap, owns, session).cloned() else {
        return Ok(());
    };
    let schema: Vec<QCol> = tbl
        .columns
        .iter()
        .enumerate()
        .map(|(i, (cn, ty))| QCol {
            qual: String::new(),
            name: cn.clone(),
            ty: ty.clone(),
            hidden: false,
            src_ord: i as u32,
        })
        .collect();
    let existing: Vec<Vec<Value>> = tbl
        .rows
        .iter()
        .filter(|r| {
            !owns.contains(&r.xmax) && (owns.contains(&r.xmin) || row_visible(r, snap, owns))
        })
        .map(|r| r.values[..].to_vec())
        .collect();
    for def in &defs {
        let exprs: Vec<Option<Expr>> = def
            .exprs
            .iter()
            .map(|e| e.as_ref().and_then(|s| crate::sql::parse_expr_str(s).ok()))
            .collect();
        if exprs
            .iter()
            .zip(def.exprs.iter())
            .any(|(p, s)| s.is_some() && p.is_none())
        {
            continue; // unparseable key expression: cannot enforce
        }
        let pred: Option<Expr> = def
            .predicate
            .as_ref()
            .and_then(|s| crate::sql::parse_expr_str(s).ok());
        if def.predicate.is_some() && pred.is_none() {
            continue;
        }
        let eval_row = |eng: &mut Engine, vals: &[Value]| -> Result<Option<IndexKey>, ExecError> {
            let mut lock_ids: Vec<(String, u64)> = Vec::new();
            let mut q = Q {
                eng,
                snap,
                own: owns.first().copied().unwrap_or(0),
                all_xids: owns.to_vec(),
                session,
                role: "postgres",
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
                hashed_exists: std::rc::Rc::new(std::cell::RefCell::new(HashMap::new())),
                immutable_fn_cache: std::rc::Rc::new(std::cell::RefCell::new(HashMap::new())),
                plan_fold_memo: std::rc::Rc::new(std::cell::RefCell::new(HashMap::new())),
                hashed_in: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                pending_updates: None,
                write: None,
            };
            let frame = Scope {
                schema: &schema,
                row: vals,
                prov: None,
            };
            let scopes = std::slice::from_ref(&frame);
            if let Some(p) = &pred {
                match eval_expr(&mut q, scopes, p)? {
                    Value::Bool(true) => {}
                    _ => return Ok(None),
                }
            }
            let mut key = Vec::with_capacity(def.cols.len());
            for (i, e) in exprs.iter().enumerate() {
                match e {
                    Some(x) => key.push(eval_expr(&mut q, scopes, x)?),
                    None => key.push(vals[def.cols[i]].clone()),
                }
            }
            Ok(Some(IndexKey(key)))
        };
        let mut existing_keys: Vec<IndexKey> = Vec::with_capacity(existing.len());
        for vals in &existing {
            if let Ok(Some(k)) = eval_row(eng, vals) {
                existing_keys.push(k);
            }
        }
        let mut batch_keys: Vec<IndexKey> = Vec::new();
        for row in rows {
            let Some(key) = eval_row(eng, row)? else {
                continue;
            };
            if !def.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue;
            }
            if existing_keys.contains(&key) || batch_keys.contains(&key) {
                match unique_verdict(eng, snap, owns, session, table, &def.name) {
                    UniqueVerdict::Queued => continue,
                    UniqueVerdict::Immediate(name) => {
                        return Err(unique_violation_err(&name));
                    }
                }
            }
            batch_keys.push(key);
        }
    }
    Ok(())
}

/// v0.71: statement-atomic UNIQUE enforcement for INSERT into a
/// partitioned parent (PG19: the per-leaf backing indexes are the
/// enforced constraints; the parent's own indexes hold no rows). Each
/// candidate row is routed to its leaf and remapped to the leaf's column
/// order, then checked against that leaf's unique indexes and against
/// earlier rows of this statement bound for the same leaf.
pub(crate) fn check_partitioned_insert_unique(
    eng: &mut Engine,
    ctx: &StmtCtx,
    table: &str,
    rows: &[Row],
) -> Result<(), ExecError> {
    let parent_cols = {
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("target still visible; engine lock held throughout");
        t.columns.clone()
    };
    // v2.24: when no leaf under this partitioned table carries any
    // unique/PK constraint, every row's per-leaf `uniques` list below
    // is empty and `unique_violations_all` can never find a hit -- the
    // whole function is a no-op. Checking that cheaply (one
    // `visible_indexes_for`/`temp_unique_cols` pass per leaf, not per
    // row) lets a plain (unconstrained) partitioned table's INSERT skip
    // the per-row `find_row_leaf` routing grouping entirely, instead of
    // paying a full leaf-routing pass (duplicating the one
    // `route_partition_inserts` already does for the same rows) for
    // zero benefit.
    let leaves = collect_partition_leaves(&eng.db, table, ctx.snap, ctx.own, ctx.session);
    // v2.44: EXCLUDE defs on the root also force the routing pass
    // (they are enforced per leaf below).
    let root_has_excl = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_some_and(|t| !t.excls.is_empty());
    let any_unique = root_has_excl
        || leaves.iter().any(|leaf| {
            // v2.31: a leaf carrying only WITHOUT OVERLAPS definitions
            // (catalog-only GiST indexes) still needs the routing pass.
            if eng
                .db
                .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                .is_some_and(|t| !wo_defs(t).is_empty())
            {
                return true;
            }
            // v2.25: ancestor unique indexes (declared on this parent or
            // higher) also count — a leaf with no local unique index can
            // still be constrained by a partitioned unique index above it.
            if !ancestor_unique_indexes(&eng.db, leaf, ctx.snap, &ctx.all_xids, ctx.session)
                .is_empty()
            {
                return true;
            }
            if eng.db.is_temp_table(ctx.session, leaf) {
                !temp_unique_cols(&eng.db, leaf, ctx.snap, &ctx.all_xids, ctx.session).is_empty()
            } else {
                eng.db
                    .visible_indexes_for(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .into_iter()
                    .any(|ix| ix.def.unique && ix.def.planner_usable)
            }
        });
    if !any_unique {
        return Ok(());
    }
    // Group candidate row indices by destination leaf (routing is
    // statement-atomic: no mutation happens here).
    let mut by_leaf: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let leaf = find_row_leaf(eng, ctx, table, row)?;
        match by_leaf.iter_mut().find(|(l, _)| *l == leaf) {
            Some((_, idxs)) => idxs.push(i),
            None => by_leaf.push((leaf, vec![i])),
        }
    }
    for (leaf, idxs) in &by_leaf {
        let leaf_cols = {
            let lt = eng
                .db
                .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("leaf still visible; engine lock held throughout");
            lt.columns.clone()
        };
        let uniques: Vec<(String, Vec<usize>, bool)> = eng
            .db
            .visible_indexes_for(leaf, ctx.snap, &ctx.all_xids, ctx.session)
            .into_iter()
            .filter(|ix| ix.def.unique && ix.def.planner_usable)
            .map(|ix| {
                (
                    ix.def.name.clone(),
                    ix.def.cols.clone(),
                    ix.def.nulls_not_distinct,
                )
            })
            .collect();
        let leaf_rows: Vec<Vec<Value>> = idxs
            .iter()
            .map(|&i| remap_parent_to_leaf(&parent_cols, &leaf_cols, &rows[i]))
            .collect();
        for (j, values) in leaf_rows.iter().enumerate() {
            for (iname, cols, nnd) in &uniques {
                let key = temp_key(cols, values);
                if !nnd && key.0.iter().any(|v| matches!(v, Value::Null)) {
                    continue; // NULLs never conflict (NULLS DISTINCT)
                }
                if leaf_rows[..j]
                    .iter()
                    .any(|prev| temp_key(cols, prev) == key)
                {
                    // v2.07: deferred leaf constraints queue against
                    // the partition root; immediate ones error naming
                    // the constraint.
                    match unique_verdict(eng, ctx.snap, &ctx.all_xids, ctx.session, leaf, iname) {
                        UniqueVerdict::Queued => continue,
                        UniqueVerdict::Immediate(_) => {
                            return Err(unique_violation_err(&leaf_constraint_name(
                                eng, ctx, leaf, iname,
                            )));
                        }
                    }
                }
            }
            let violated = eng.db.unique_violations_all(
                leaf,
                values,
                None,
                ctx.snap,
                &ctx.all_xids,
                ctx.session,
            );
            for name in violated {
                match unique_verdict(eng, ctx.snap, &ctx.all_xids, ctx.session, leaf, &name) {
                    UniqueVerdict::Queued => continue,
                    UniqueVerdict::Immediate(_) => {
                        return Err(unique_violation_err(&leaf_constraint_name(
                            eng, ctx, leaf, &name,
                        )));
                    }
                }
            }
        }
        // v2.25: unique indexes declared on ancestors of this leaf
        // (a partitioned unique index on the parent has a child index
        // here in PG) — checked against the statement's own rows for
        // this leaf and the leaf's existing rows.
        let anc = ancestor_unique_indexes(&eng.db, leaf, ctx.snap, &ctx.all_xids, ctx.session);
        if !anc.is_empty() {
            check_leaf_ancestor_uniques(
                &eng.db,
                leaf,
                &leaf_rows,
                &anc,
                ctx.snap,
                &ctx.all_xids,
                ctx.session,
            )?;
        }
        // v2.31: WITHOUT OVERLAPS defs declared on the partitioned
        // parent ride the ancestors' UniqueDefs; the leaf's own copies
        // (when propagated) are checked by the same scan against the
        // leaf's defs — but a WO def on the parent has no equality
        // index, so check the parent's WO defs mapped onto the leaf
        // explicitly when the leaf carries none of its own.
        check_without_overlaps_batch(
            eng,
            leaf,
            &leaf_rows,
            &[],
            ctx.snap,
            &ctx.all_xids,
            ctx.session,
        )?;
        // v2.44: EXCLUDE constraints declared on the partitioned
        // root are enforced per leaf (the leaf carries no copy of
        // the definition; element columns resolve by name).
        check_exclusion_for_leaf(eng, ctx, table, leaf, &leaf_rows)?;
    }
    Ok(())
}

/// v2.44: enforce the partitioned ROOT's exclusion definitions
/// against one leaf's batch + existing rows.
fn check_exclusion_for_leaf(
    eng: &mut Engine,
    ctx: &StmtCtx,
    root: &str,
    leaf: &str,
    leaf_rows: &[Vec<Value>],
) -> Result<(), ExecError> {
    let rt = match eng
        .db
        .find_table(root, ctx.snap, &ctx.all_xids, ctx.session)
    {
        Some(t) => t.clone(),
        None => return Ok(()),
    };
    if rt.excls.is_empty() || leaf_rows.is_empty() {
        return Ok(());
    }
    let lt = match eng
        .db
        .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
    {
        Some(t) => t.clone(),
        None => return Ok(()),
    };
    let existing: Vec<Row> = lt
        .rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        .map(|r| r.values.clone())
        .collect();
    for def in &rt.excls {
        if excl_deferred_now(eng, ctx, root, def) {
            crate::exec::deferred::queue_excl(eng, ctx.session, root, &def.name);
            continue;
        }
        check_one_excl_def(eng, ctx, &lt, leaf, def, leaf_rows, &existing, false)?;
    }
    Ok(())
}

/// v2.25: one unique index declared on an ANCESTOR of a partition leaf,
/// mapped onto the leaf's column positions. In PG19 a partitioned index
/// has a physical child index on every leaf and ExecInsert enforces the
/// leaf's own indexes; this engine keeps no child index objects (the
/// catalog model is unchanged), so INSERT-time enforcement consults the
/// ancestors' index definitions directly.
pub(crate) struct AncestorUnique {
    /// The name PG's 23505 names: the constraint name for a
    /// constraint-backed index, else the PG child-index name
    /// (`<leaf>_<key cols>_idx`, ChooseIndexName dedup rules).
    pub report_name: String,
    /// Key column positions in the LEAF's column order.
    pub cols: Vec<usize>,
    pub nulls_not_distinct: bool,
}

/// v2.25: the 23505 report name for `ix` (an index on ancestor `anc`)
/// as enforced on `leaf`.
pub(crate) fn ancestor_index_report_name(
    db: &Database,
    anc: &str,
    ix: &IndexDef,
    leaf: &str,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> String {
    if ix.internal {
        // Constraint-backed: PG names the constraint (the child's
        // constraint carries the parent's name).
        if let Some(t) = db.find_table(anc, snap, owns, session) {
            let is_child = t.partition.as_ref().is_some_and(|p| p.parent.is_some());
            let mut defs: Vec<&UniqueDef> = t.uniques.iter().collect();
            if let Some(pk) = &t.pkey {
                defs.push(pk);
            }
            for u in defs {
                let is_pk = t.pkey.as_ref().is_some_and(|pk| pk.name == u.name);
                if constraint_index_name(anc, u, is_pk, is_child) == ix.name {
                    return u.name.clone();
                }
            }
        }
    }
    // Standalone index: ChooseIndexName on the leaf.
    let base = format!("{}_{}_idx", leaf, ix.col_names.join("_"));
    let mut cand = base.clone();
    let mut i = 1;
    while db.find_index(&cand, snap, owns).is_some()
        || db.find_table(&cand, snap, owns, session).is_some()
    {
        cand = format!("{}{}", base, i);
        i += 1;
    }
    cand
}

/// v2.25: every unique, planner-usable index on every ancestor of
/// `leaf` (nearest ancestor first), mapped to leaf column positions.
/// An index the leaf already backs with an equivalent unique index
/// (same key position SET — e.g. a UNIQUE/PK constraint propagated at
/// PARTITION OF time, which the leaf-local checks already enforce) is
/// skipped, as is an index naming a column the leaf no longer has.
pub(crate) fn ancestor_unique_indexes(
    db: &Database,
    leaf: &str,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> Vec<AncestorUnique> {
    let Some(lt) = db.find_table(leaf, snap, owns, session) else {
        return Vec::new();
    };
    if lt.partition.as_ref().is_none_or(|p| p.parent.is_none()) {
        return Vec::new();
    }
    let mut own_sets: Vec<Vec<usize>> = db
        .visible_indexes_for(leaf, snap, owns, session)
        .into_iter()
        .filter(|ix| ix.def.unique && ix.def.planner_usable)
        .map(|ix| {
            let mut c = ix.def.cols.clone();
            c.sort_unstable();
            c
        })
        .collect();
    own_sets.extend(
        temp_unique_cols(db, leaf, snap, owns, session)
            .into_iter()
            .map(|(_, mut c, _)| {
                c.sort_unstable();
                c
            }),
    );
    let mut out = Vec::new();
    let mut cur = lt.partition.as_ref().and_then(|p| p.parent.clone());
    let mut hops = 0usize;
    while let Some(anc) = cur {
        hops += 1;
        if hops > 10_000 {
            break;
        }
        let Some(at) = db.find_table(&anc, snap, owns, session) else {
            break;
        };
        for ix in db.visible_indexes_for(&anc, snap, owns, session) {
            if !ix.def.unique || !ix.def.planner_usable {
                continue;
            }
            let mapped: Option<Vec<usize>> = ix
                .def
                .col_names
                .iter()
                .map(|n| lt.column_index(n))
                .collect();
            let Some(cols) = mapped else { continue };
            let mut sorted = cols.clone();
            sorted.sort_unstable();
            if own_sets.contains(&sorted) {
                continue;
            }
            out.push(AncestorUnique {
                report_name: ancestor_index_report_name(
                    db, &anc, &ix.def, leaf, snap, owns, session,
                ),
                cols,
                nulls_not_distinct: ix.def.nulls_not_distinct,
            });
        }
        cur = at.partition.as_ref().and_then(|p| p.parent.clone());
    }
    out
}

/// v2.25: does a visible existing row of `leaf` already carry `key`
/// over `cols`? Mirrors the visibility rule of
/// unique_violations_all_multi's temp-table branch (a version deleted
/// by us does not conflict; our own or snapshot-visible versions do),
/// with IndexKey comparison so cross-type equality (numeric 1 vs
/// integer 1) matches index semantics.
pub(crate) fn leaf_existing_key_conflict(
    db: &Database,
    leaf: &str,
    cols: &[usize],
    key: &IndexKey,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> bool {
    let Some(t) = db.find_table(leaf, snap, owns, session) else {
        return false;
    };
    t.rows.iter().any(|r| {
        if owns.contains(&r.xmax) {
            return false; // deleted by us: not a conflict
        }
        if !(owns.contains(&r.xmin) || row_visible(r, snap, owns)) {
            return false;
        }
        temp_key(cols, &r.values) == *key
    })
}

/// v2.25: statement-atomic check of `rows` (in LEAF column order,
/// none of them inserted yet) against the leaf's ancestor unique
/// indexes: in-batch duplicates and conflicts with existing rows.
pub(crate) fn check_leaf_ancestor_uniques(
    db: &Database,
    leaf: &str,
    rows: &[Vec<Value>],
    anc: &[AncestorUnique],
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> Result<(), ExecError> {
    // v2.25.1: `rows[..j].iter().any(...)` rescanned every earlier row
    // of the batch for every row, making one multi-row INSERT's
    // in-batch duplicate check O(batch_len^2) per ancestor unique
    // index -- the exact anti-pattern `check_insert_unique` already
    // avoids with a per-constraint `BTreeSet<IndexKey>` (see its
    // v2.05 comment). Mirror that here: one ordered-set membership
    // check + insert per row, same `IndexKey`/`index_key_cmp`
    // cross-type-equality semantics.
    let mut seen: Vec<BTreeSet<IndexKey>> = vec![BTreeSet::new(); anc.len()];
    for values in rows.iter() {
        for (au, seen_keys) in anc.iter().zip(seen.iter_mut()) {
            let key = temp_key(&au.cols, values);
            if !au.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue; // NULLs never conflict (NULLS DISTINCT)
            }
            let in_batch_dup = !seen_keys.insert(key.clone());
            if in_batch_dup
                || leaf_existing_key_conflict(db, leaf, &au.cols, &key, snap, owns, session)
            {
                return Err(unique_violation_err(&au.report_name));
            }
        }
    }
    Ok(())
}

/// v2.25: do any two visible rows of `leaf` share a key over `cols`
/// (the within-leaf duplicate scan PG performs when it builds a child
/// index at CREATE INDEX / ATTACH PARTITION time)?
pub(crate) fn leaf_within_dup(
    db: &Database,
    leaf: &str,
    cols: &[usize],
    nulls_not_distinct: bool,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> bool {
    let Some(t) = db.find_table(leaf, snap, owns, session) else {
        return false;
    };
    let mut seen: BTreeSet<IndexKey> = BTreeSet::new();
    for r in &t.rows {
        if owns.contains(&r.xmax) {
            continue;
        }
        if !(owns.contains(&r.xmin) || row_visible(r, snap, owns)) {
            continue;
        }
        let key = temp_key(cols, &r.values);
        if !nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
            continue;
        }
        if !seen.insert(key) {
            return true;
        }
    }
    false
}

/// v2.25: validate that attaching `child`'s subtree under the chain
/// ending at `parent` creates no within-leaf duplicate for any unique
/// index on `parent` or its ancestors (PG builds a child index per
/// leaf at ATTACH and fails 23505 on duplicates). Called from
/// attach_partition before any mutation.
pub(crate) fn validate_attach_ancestor_uniques(
    eng: &Engine,
    ctx: &StmtCtx,
    parent: &str,
    child: &str,
) -> Result<(), ExecError> {
    // Ancestor chain including the parent itself.
    let mut chain: Vec<String> = Vec::new();
    let mut cur = Some(parent.to_string());
    let mut hops = 0usize;
    while let Some(name) = cur {
        hops += 1;
        if hops > 10_000 {
            break;
        }
        let Some(t) = eng
            .db
            .find_table(&name, ctx.snap, &ctx.all_xids, ctx.session)
        else {
            break;
        };
        chain.push(name.clone());
        cur = t.partition.as_ref().and_then(|p| p.parent.clone());
    }
    let leaves = collect_partition_leaves(&eng.db, child, ctx.snap, ctx.own, ctx.session);
    for anc in &chain {
        for ix in eng
            .db
            .visible_indexes_for(anc, ctx.snap, &ctx.all_xids, ctx.session)
        {
            if !ix.def.unique || !ix.def.planner_usable {
                continue;
            }
            for leaf in &leaves {
                let Some(lt) = eng
                    .db
                    .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                else {
                    continue;
                };
                let mapped: Option<Vec<usize>> = ix
                    .def
                    .col_names
                    .iter()
                    .map(|n| lt.column_index(n))
                    .collect();
                let Some(cols) = mapped else { continue };
                // A leaf already backing an equivalent unique index
                // cannot hold duplicates.
                let mut sorted = cols.clone();
                sorted.sort_unstable();
                let backed = eng
                    .db
                    .visible_indexes_for(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .into_iter()
                    .filter(|x| x.def.unique && x.def.planner_usable)
                    .any(|x| {
                        let mut c = x.def.cols.clone();
                        c.sort_unstable();
                        c == sorted
                    });
                if backed {
                    continue;
                }
                if leaf_within_dup(
                    &eng.db,
                    leaf,
                    &cols,
                    ix.def.nulls_not_distinct,
                    ctx.snap,
                    &ctx.all_xids,
                    ctx.session,
                ) {
                    return Err(unique_violation_err(&ancestor_index_report_name(
                        &eng.db,
                        anc,
                        &ix.def,
                        leaf,
                        ctx.snap,
                        &ctx.all_xids,
                        ctx.session,
                    )));
                }
            }
        }
    }
    Ok(())
}

/// v0.22: (constraint name, key column positions) for a temp table's
/// PRIMARY KEY / UNIQUE constraints, which have no backing indexes.
/// Used wherever the permanent path reads unique indexes.
pub(crate) fn temp_unique_cols(
    db: &Database,
    table: &str,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> Vec<(String, Vec<usize>, bool)> {
    let Some(t) = db.find_table(table, snap, owns, session) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push = |u: &UniqueDef| {
        let cols: Vec<usize> = u.cols.iter().filter_map(|c| t.column_index(c)).collect();
        if cols.len() == u.cols.len() {
            out.push((u.name.clone(), cols, u.nulls_not_distinct));
        }
    };
    if let Some(pk) = &t.pkey {
        push(pk);
    }
    for u in &t.uniques {
        push(u);
    }
    out
}

/// v0.22: build an `IndexKey` over `cols` positions of `values`, so temp
/// constraint checks compare with index key semantics (`index_key_cmp`),
/// not raw `==` — exactly what `Index::key_for` does for real indexes.
pub(crate) fn temp_key(cols: &[usize], values: &[Value]) -> IndexKey {
    IndexKey(cols.iter().map(|&p| values[p].clone()).collect())
}

/// Same comparison as `temp_key(cols, a) == temp_key(cols, b)` (index-key
/// semantics via `index_key_cmp`, not raw `==`), but without allocating an
/// `IndexKey` for either side — for scans that run this per candidate
/// instead of once.
pub(crate) fn temp_key_eq(cols: &[usize], a: &[Value], b: &[Value]) -> bool {
    cols.iter()
        .all(|&c| index_key_cmp(&a[c], &b[c]) == Ordering::Equal)
}

/// Pairwise UNIQUE check for UPDATE's planned rows: the index still holds
/// only the old entries at plan time, so new-vs-new conflicts need an
/// explicit pass.
/// v0.22: temp tables have no backing indexes; their constraints are
/// checked by column positions with index key semantics.
/// v2.06: same rescan-every-earlier-row shape as `check_insert_unique`
/// had before its `BTreeSet<IndexKey>` fix (see there) -- O(plan_len) per
/// row, O(plan_len^2) per statement. Same fix: one `BTreeSet<IndexKey>`
/// per unique constraint, checked and extended incrementally.
pub(crate) fn check_update_unique_pairs(
    eng: &Engine,
    table: &str,
    plan: &[(u64, u64, Row)],
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> Result<(), ExecError> {
    let db = &eng.db;
    let uniques: Vec<(String, Vec<usize>, bool)> = if db.is_temp_table(session, table) {
        temp_unique_cols(db, table, snap, owns, session)
    } else {
        db.visible_indexes_for(table, snap, owns, session)
            .into_iter()
            .filter(|ix| ix.def.unique && ix.def.planner_usable)
            .map(|ix| {
                (
                    ix.def.name.clone(),
                    ix.def.cols.clone(),
                    ix.def.nulls_not_distinct,
                )
            })
            .collect()
    };
    let mut seen: Vec<BTreeSet<IndexKey>> = vec![BTreeSet::new(); uniques.len()];
    for (_, _, values) in plan {
        for ((cname, cols, nnd), seen_keys) in uniques.iter().zip(seen.iter_mut()) {
            let key = temp_key(cols, values);
            if !nnd && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue;
            }
            if !seen_keys.insert(key) {
                // v2.07: a pairwise conflict on a currently-deferred
                // constraint queues commit-time revalidation instead.
                match unique_verdict(eng, snap, owns, session, table, cname) {
                    UniqueVerdict::Queued => continue,
                    UniqueVerdict::Immediate(name) => {
                        return Err(unique_violation_err(&name));
                    }
                }
            }
        }
    }
    Ok(())
}

/// v2.31: overlap (&&) between two range/multirange values in any
/// combination (PG rangetypes/multirangetypes &&).
pub(crate) fn values_overlap(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Range(x), Value::Range(y)) => crate::exec::ranges::range_overlaps(x, y),
        (Value::Range(x), Value::Multirange(y)) => crate::exec::ranges::multi_overlaps(
            &crate::exec::ranges::multi_from_range((**x).clone()),
            y,
        ),
        (Value::Multirange(x), Value::Range(y)) => crate::exec::ranges::multi_overlaps(
            x,
            &crate::exec::ranges::multi_from_range((**y).clone()),
        ),
        (Value::Multirange(x), Value::Multirange(y)) => crate::exec::ranges::multi_overlaps(x, y),
        _ => false,
    }
}

/// v2.31: is this value an empty range / empty multirange?
pub(crate) fn value_is_empty_range(v: &Value) -> bool {
    match v {
        Value::Range(r) => r.empty,
        Value::Multirange(m) => m.ranges.is_empty(),
        _ => false,
    }
}

/// v2.31: the WITHOUT OVERLAPS definitions of a table (PK + UNIQUEs).
pub(crate) fn wo_defs(t: &Table) -> Vec<&UniqueDef> {
    let mut out = Vec::new();
    if let Some(pk) = &t.pkey {
        if pk.without_overlaps {
            out.push(pk);
        }
    }
    for u in &t.uniques {
        if u.without_overlaps {
            out.push(u);
        }
    }
    out
}

fn wo_key_text(cols: &[String], pos: &[usize], values: &[Value]) -> String {
    let names = cols.join(", ");
    let vals: Vec<String> = pos
        .iter()
        .map(|&i| {
            values
                .get(i)
                .and_then(|v| v.to_text())
                .unwrap_or_else(|| "null".to_string())
        })
        .collect();
    format!("Key ({})=({})", names, vals.join(", "))
}

/// v2.31: exclusion-semantics check for one WO definition over a
/// batch of candidate rows (PG19 execIndexing.c): an empty range /
/// multirange is 23514 (checked BEFORE the NULL bypass); a row with
/// any NULL key part never conflicts (UNIQUE NULLS DISTINCT; PK
/// NULLs are rejected by the not-null machinery); otherwise a
/// conflict is scalar-prefix equality + range overlap, reported as
/// 23P01. `existing` are the visible rows to test against (already
/// exclusion-filtered by the caller); in create mode the batch is
/// empty and `existing` is tested pairwise against itself.
pub(crate) fn check_one_wo_def(
    t: &Table,
    table: &str,
    def: &UniqueDef,
    batch: &[Vec<Value>],
    existing: &[Row],
    create_mode: bool,
) -> Result<(), ExecError> {
    let pos: Vec<usize> = def.cols.iter().filter_map(|c| t.column_index(c)).collect();
    if pos.len() != def.cols.len() || pos.is_empty() {
        return Ok(());
    }
    let (prefix, last) = pos.split_at(pos.len() - 1);
    let last = last[0];
    let empty_err = |values: &[Value]| -> ExecError {
        let _ = values;
        ExecError {
            code: "23514",
            message: format!(
                "empty WITHOUT OVERLAPS value found in column \"{}\" in relation \"{}\"",
                def.cols.last().cloned().unwrap_or_default(),
                table
            ),
            detail: None,
            hint: None,
        }
    };
    let conflict_err = |new: &[Value], old: &[Value]| -> ExecError {
        if create_mode {
            exec_err_detail(
                "23P01",
                format!("could not create exclusion constraint \"{}\"", def.name),
                format!(
                    "{} conflicts with key {}.",
                    wo_key_text(&def.cols, &pos, new),
                    wo_key_text(&def.cols, &pos, old).replacen("Key ", "", 1)
                ),
            )
        } else {
            exec_err_detail(
                "23P01",
                format!(
                    "conflicting key value violates exclusion constraint \"{}\"",
                    def.name
                ),
                format!(
                    "{} conflicts with existing key {}.",
                    wo_key_text(&def.cols, &pos, new),
                    wo_key_text(&def.cols, &pos, old).replacen("Key ", "", 1)
                ),
            )
        }
    };
    let conflicts = |a: &[Value], b: &[Value]| -> bool {
        prefix.iter().all(|&i| {
            crate::exec::constraint::fk_key_eq(
                a.get(i).unwrap_or(&Value::Null),
                b.get(i).unwrap_or(&Value::Null),
            )
        }) && values_overlap(
            a.get(last).unwrap_or(&Value::Null),
            b.get(last).unwrap_or(&Value::Null),
        )
    };
    let skippable = |values: &[Value]| -> bool {
        pos.iter()
            .any(|&i| matches!(values.get(i), Some(Value::Null) | None))
    };
    // Empty-range check runs before any NULL bypass (PG19). Two plain
    // loops (batch, then existing) instead of one chained/mapped
    // iterator: `existing` is now `&[Row]` rather than `&[Vec<Value>]`
    // (see check_without_overlaps_batch below), and in a debug build
    // an extra `Iterator::map` adaptor per side is real per-item call
    // overhead, not something the compiler folds away.
    for values in batch.iter() {
        if value_is_empty_range(values.get(last).unwrap_or(&Value::Null)) {
            return Err(empty_err(values));
        }
    }
    for row in existing.iter() {
        let values = &row[..];
        if value_is_empty_range(values.get(last).unwrap_or(&Value::Null)) {
            return Err(empty_err(values));
        }
    }
    for (j, values) in batch.iter().enumerate() {
        if skippable(values) {
            continue;
        }
        for old in existing.iter() {
            let old = &old[..];
            if skippable(old) {
                continue;
            }
            if conflicts(values, old) {
                return Err(conflict_err(values, old));
            }
        }
        for old in &batch[..j] {
            if skippable(old) {
                continue;
            }
            if conflicts(values, old) {
                return Err(conflict_err(values, old));
            }
        }
    }
    if create_mode {
        for (j, values) in existing.iter().enumerate() {
            if skippable(values) {
                continue;
            }
            for old in &existing[..j] {
                if skippable(old) {
                    continue;
                }
                if conflicts(values, old) {
                    return Err(conflict_err(values, old));
                }
            }
        }
    }
    Ok(())
}

/// v2.31: WITHOUT OVERLAPS enforcement for a batch of new rows on
/// `table` (INSERT / UPDATE final images). `exclude_ids` are row ids
/// whose current versions the batch replaces (UPDATE). No-op when
/// the table carries no WO definition.
pub(crate) fn check_without_overlaps_batch(
    eng: &Engine,
    table: &str,
    batch: &[Vec<Value>],
    exclude_ids: &[u64],
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
) -> Result<(), ExecError> {
    let db = &eng.db;
    let Some(t) = db.find_table(table, snap, owns, session) else {
        return Ok(());
    };
    let defs = wo_defs(t);
    if defs.is_empty() {
        return Ok(());
    }
    // v2.31 fix: Row is Arc<Vec<Value>>, so cloning the Row itself is
    // a refcount bump, not a per-cell deep copy -- unlike the
    // previous `r.values[..].to_vec()`, which copied every cell
    // (including a fresh heap allocation per boxed Range value) of
    // every visible row, on every single INSERT/UPDATE into a WO
    // table, regardless of batch size.
    let existing: Vec<Row> = t
        .rows
        .iter()
        .filter(|r| row_visible(r, snap, owns))
        .filter(|r| !exclude_ids.contains(&r.id))
        .map(|r| r.values.clone())
        .collect();
    for def in defs {
        check_one_wo_def(t, table, def, batch, &existing, false)?;
    }
    Ok(())
}

/// v2.31: ADD CONSTRAINT / CREATE INDEX-time validation of the
/// rows already in `t` for one WO definition (23P01 "could not
/// create", 23514 on empty values).
pub(crate) fn validate_without_overlaps_existing(
    t: &Table,
    table: &str,
    def: &UniqueDef,
    snap: &Snapshot,
    owns: &[u64],
) -> Result<(), ExecError> {
    let existing: Vec<Row> = t
        .rows
        .iter()
        .filter(|r| row_visible(r, snap, owns))
        .map(|r| r.values.clone())
        .collect();
    check_one_wo_def(t, table, def, &[], &existing, true)
}

// ===== v2.44: EXCLUDE constraint enforcement (PG19 execIndexing.c
// check_exclusion_constraint / check_exclusion_or_unique_constraint,
// scan-based like the WO machinery: the backing GiST/btree index is
// catalog-only in this engine). A conflict needs, for some pair of
// rows that both satisfy the partial predicate, EVERY element
// operator to hold; an operator yielding NULL (any NULL operand)
// means no conflict for that element. =====

/// The display label of one exclusion element: the column name for
/// a plain column reference, else the element's source text.
pub(crate) fn excl_elem_label(t: &Table, elem: &ExclElem) -> String {
    if let Expr::Column { name, .. } = &elem.expr {
        if t.column_index(name).is_some() {
            return name.clone();
        }
    }
    elem.sql.clone()
}

/// `Key (a, b)=(1, 2)` for the 23P01 DETAIL (PG19
/// index_build_error_details / report exclusion detail shape).
fn excl_key_text(t: &Table, def: &ExclDef, vals: &[Value]) -> String {
    let cols: Vec<String> = def.elems.iter().map(|e| excl_elem_label(t, e)).collect();
    let vs: Vec<String> = vals
        .iter()
        .map(|v| match v.to_text() {
            Some(s) => s,
            None => "null".to_string(),
        })
        .collect();
    format!("Key ({})=({})", cols.join(", "), vs.join(", "))
}

/// Evaluate one row against an exclusion definition: the element
/// values plus whether the row is IN the index at all (partial
/// predicate satisfied). Element expressions evaluate over the
/// table's columns via the ordinary expression machinery.
pub(crate) fn eval_excl_row(
    eng: &mut Engine,
    ctx: &StmtCtx,
    t: &Table,
    def: &ExclDef,
    values: &[Value],
) -> Result<(Vec<Value>, bool), ExecError> {
    let schema: Vec<QCol> = t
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
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng,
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
        hashed_exists: Rc::new(RefCell::new(HashMap::new())),
        immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
        hashed_in: Rc::new(RefCell::new(Vec::new())),
        pending_updates: None,
        write: None,
    };
    let frame = Scope {
        schema: &schema,
        row: values,
        prov: None,
    };
    if let Some(pred) = &def.predicate {
        let pv = eval_expr(&mut q, &[frame.clone()], pred)?;
        if !matches!(pv, Value::Bool(true)) {
            return Ok((Vec::new(), false));
        }
    }
    let mut out = Vec::with_capacity(def.elems.len());
    for e in &def.elems {
        out.push(eval_expr(&mut q, &[frame.clone()], &e.expr)?);
    }
    Ok((out, true))
}

/// Does exclusion operator `op` hold between element values `a`
/// and `b` (PG19: the operator's procedure result; NULL on either
/// side means the operator yields NULL, i.e. no conflict)?
/// `elem_ty` is the static type of a plain-column element (None for
/// expression elements), used to pick the geometric reading of the
/// text-carried values.
pub(crate) fn excl_op_holds(
    eng: &mut Engine,
    ctx: &StmtCtx,
    elem_ty: Option<ColType>,
    op: &str,
    a: &Value,
    b: &Value,
) -> Result<bool, ExecError> {
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return Ok(false);
    }
    // Range / multirange family: the ranges module's operator
    // evaluator (same code the expression layer dispatches to).
    if matches!(a, Value::Range(_) | Value::Multirange(_))
        || matches!(b, Value::Range(_) | Value::Multirange(_))
    {
        let jop = match op {
            "&&" => Some(JsonOp::Overlaps),
            "@>" => Some(JsonOp::Contains),
            "<@" => Some(JsonOp::ContainedBy),
            "-|-" => Some(JsonOp::Adjacent),
            "&<" => Some(JsonOp::OverLeft),
            "&>" => Some(JsonOp::OverRight),
            _ => None,
        };
        if let Some(jop) = jop {
            return match super::ranges::eval_range_op(jop, a, b)? {
                Value::Bool(x) => Ok(x),
                _ => Ok(false),
            };
        }
        if op == "=" {
            return Ok(crate::exec::constraint::fk_key_eq(a, b));
        }
        if op == "<>" {
            return Ok(!crate::exec::constraint::fk_key_eq(a, b));
        }
    }
    // Geometric family (values are canonical text; elem_ty picks
    // the reading).
    if let Some(ty) = elem_ty {
        if matches!(
            ty,
            ColType::Circle | ColType::BoxGeo | ColType::Point | ColType::Polygon
        ) {
            let (Value::Text(ta), Value::Text(tb)) = (a, b) else {
                return Ok(false);
            };
            match (ty, op) {
                (ColType::Circle, "&&") => {
                    let ca = super::geometry::parse_circle(ta);
                    let cb = super::geometry::parse_circle(tb);
                    return Ok(match (ca, cb) {
                        (Some(x), Some(y)) => super::geometry::circles_overlap(&x, &y),
                        _ => false,
                    });
                }
                (ColType::BoxGeo, "&&") => {
                    let ba = super::geometry::parse_box(ta);
                    let bb = super::geometry::parse_box(tb);
                    return Ok(match (ba, bb) {
                        (Some(x), Some(y)) => super::geometry::boxes_overlap(&x, &y),
                        _ => false,
                    });
                }
                (ColType::BoxGeo, "<@") => {
                    let ba = super::geometry::parse_box(ta);
                    let bb = super::geometry::parse_box(tb);
                    return Ok(match (ba, bb) {
                        (Some(x), Some(y)) => super::geometry::box_contained(&x, &y),
                        _ => false,
                    });
                }
                (ColType::Polygon, "&&") => {
                    // PG polygon && is exact; the boundbox test is
                    // the gist-consistent approximation this engine
                    // uses for catalog-only gist semantics.
                    let pa = super::geometry::parse_polygon(ta);
                    let pb = super::geometry::parse_polygon(tb);
                    return Ok(match (pa, pb) {
                        (Some(x), Some(y)) => super::geometry::boxes_overlap(
                            &super::geometry::polygon_bbox(&x),
                            &super::geometry::polygon_bbox(&y),
                        ),
                        _ => false,
                    });
                }
                (ColType::BoxGeo, "@>") => {
                    let ba = super::geometry::parse_box(ta);
                    let bb = super::geometry::parse_box(tb);
                    return Ok(match (ba, bb) {
                        (Some(x), Some(y)) => super::geometry::box_contained(&y, &x),
                        _ => false,
                    });
                }
                (_, "=") => return Ok(ta == tb),
                (_, "<>") => return Ok(ta != tb),
                _ => {}
            }
        }
    }
    // Expression elements carry no static type: when both values
    // are text, try the geometric readings (a `(x::circle)` element
    // evaluates to canonical circle text, etc.).
    if let (Value::Text(ta), Value::Text(tb)) = (a, b) {
        if op == "&&" {
            if let (Some(x), Some(y)) = (
                super::geometry::parse_circle(ta),
                super::geometry::parse_circle(tb),
            ) {
                return Ok(super::geometry::circles_overlap(&x, &y));
            }
            if let (Some(x), Some(y)) = (
                super::geometry::parse_box(ta),
                super::geometry::parse_box(tb),
            ) {
                return Ok(super::geometry::boxes_overlap(&x, &y));
            }
        }
        if op == "<@" || op == "@>" {
            if let (Some(x), Some(y)) = (
                super::geometry::parse_box(ta),
                super::geometry::parse_box(tb),
            ) {
                return Ok(if op == "<@" {
                    super::geometry::box_contained(&x, &y)
                } else {
                    super::geometry::box_contained(&y, &x)
                });
            }
        }
    }
    // Array overlap: any common non-NULL element.
    if op == "&&" {
        if let (Value::Array(x), Value::Array(y)) = (a, b) {
            let common = x.elems.iter().any(|e| {
                !matches!(e, Value::Null)
                    && y.elems
                        .iter()
                        .any(|f| crate::exec::constraint::fk_key_eq(e, f))
            });
            return Ok(common);
        }
    }
    match op {
        "=" => Ok(crate::exec::constraint::fk_key_eq(a, b)),
        "<>" | "!=" => Ok(!crate::exec::constraint::fk_key_eq(a, b)),
        "<" | "<=" | ">" | ">=" => {
            let cmp = super::funcs::compare_values(a, b, false, None)?;
            Ok(match (op, cmp) {
                ("<", Ordering::Less) => true,
                ("<=", Ordering::Less | Ordering::Equal) => true,
                (">", Ordering::Greater) => true,
                (">=", Ordering::Greater | Ordering::Equal) => true,
                _ => false,
            })
        }
        _ => {
            // Generic fallback: evaluate `a <op> b` through the
            // expression machinery (covers jsonb @>/<@, text ~,
            // etc. for expression elements and exotic pairings).
            let _ = (eng, ctx);
            Err(exec_err(
                "42883",
                format!(
                    "operator does not exist: {} {} {}",
                    a.type_name().to_lowercase(),
                    op,
                    b.type_name().to_lowercase()
                ),
            ))
        }
    }
}

/// The static type of a plain-column element (for operator
/// dispatch); None for expression elements.
fn excl_elem_type(t: &Table, elem: &ExclElem) -> Option<ColType> {
    if let Expr::Column { name, .. } = &elem.expr {
        t.column_index(name).map(|i| t.columns[i].1)
    } else {
        None
    }
}

/// Check one exclusion definition: `batch` rows (already
/// element-evaluated pairs are computed here) against `existing`
/// visible rows, plus batch-internal pairs; in create mode the
/// batch is empty and `existing` is checked pairwise (PG19's
/// could-not-create wording).
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_one_excl_def(
    eng: &mut Engine,
    ctx: &StmtCtx,
    t: &Table,
    _table: &str,
    def: &ExclDef,
    batch: &[Vec<Value>],
    existing: &[Row],
    create_mode: bool,
) -> Result<(), ExecError> {
    let elem_tys: Vec<Option<ColType>> = def.elems.iter().map(|e| excl_elem_type(t, e)).collect();
    let mut batch_vals: Vec<Vec<Value>> = Vec::with_capacity(batch.len());
    for row in batch {
        let (vals, in_idx) = eval_excl_row(eng, ctx, t, def, row)?;
        if in_idx {
            batch_vals.push(vals);
        }
    }
    let mut existing_vals: Vec<Vec<Value>> = Vec::with_capacity(existing.len());
    for r in existing {
        let (vals, in_idx) = eval_excl_row(eng, ctx, t, def, r)?;
        if in_idx {
            existing_vals.push(vals);
        }
    }
    let pair_conflicts = |eng: &mut Engine, a: &[Value], b: &[Value]| -> Result<bool, ExecError> {
        for (i, e) in def.elems.iter().enumerate() {
            if !excl_op_holds(eng, ctx, elem_tys[i], &e.op, &a[i], &b[i])? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let conflict_err = |new: &[Value], old: &[Value]| -> ExecError {
        if create_mode {
            exec_err_detail(
                "23P01",
                format!("could not create exclusion constraint \"{}\"", def.name),
                format!(
                    "{} conflicts with key {}.",
                    excl_key_text(t, def, new),
                    excl_key_text(t, def, old).replacen("Key ", "", 1)
                ),
            )
        } else {
            exec_err_detail(
                "23P01",
                format!(
                    "conflicting key value violates exclusion constraint \"{}\"",
                    def.name
                ),
                format!(
                    "{} conflicts with existing key {}.",
                    excl_key_text(t, def, new),
                    excl_key_text(t, def, old).replacen("Key ", "", 1)
                ),
            )
        }
    };
    if create_mode {
        for i in 0..existing_vals.len() {
            for j in (i + 1)..existing_vals.len() {
                if pair_conflicts(eng, &existing_vals[i], &existing_vals[j])? {
                    return Err(conflict_err(&existing_vals[j], &existing_vals[i]));
                }
            }
        }
        return Ok(());
    }
    for (bi, bv) in batch_vals.iter().enumerate() {
        for ev in &existing_vals {
            if pair_conflicts(eng, bv, ev)? {
                return Err(conflict_err(bv, ev));
            }
        }
        for ov in batch_vals.iter().skip(bi + 1) {
            if pair_conflicts(eng, bv, ov)? {
                return Err(conflict_err(ov, bv));
            }
        }
    }
    Ok(())
}

/// Is this exclusion constraint deferred for the current
/// transaction (deferrable + INITIALLY DEFERRED, or SET CONSTRAINTS
/// DEFERRED named it)? Mirrors unique_mode_deferred's table-level
/// reading (see deferred.rs).
pub(crate) fn excl_deferred_now(eng: &Engine, ctx: &StmtCtx, table: &str, def: &ExclDef) -> bool {
    if !def.deferrable {
        return false;
    }
    crate::exec::deferred::constraint_deferred_now(
        eng,
        ctx,
        table,
        &def.name,
        def.deferrable,
        def.initially_deferred,
    )
}

/// Check every non-deferred exclusion constraint of `table`
/// against a batch of new/updated rows (the DML entry point,
/// called beside the WO batch check). Deferred constraints are
/// queued for the end-of-statement/transaction revalidation.
pub(crate) fn check_exclusion_batch(
    eng: &mut Engine,
    ctx: &StmtCtx,
    table: &str,
    batch: &[Vec<Value>],
    exclude_ids: &[u64],
) -> Result<(), ExecError> {
    if batch.is_empty() {
        return Ok(());
    }
    // v2.44 fix: check for the (common) no-EXCLUDE-constraints case on
    // the borrow before cloning the whole table -- cloning unconditionally
    // made every INSERT/UPDATE batch pay for an O(table size) deep clone
    // of every row even when the table has no EXCLUDE constraint at all.
    let Some(t) = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
    else {
        return Ok(());
    };
    if t.excls.is_empty() {
        return Ok(());
    }
    let t = t.clone();
    let existing: Vec<Row> = t
        .rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids) && !exclude_ids.contains(&r.id))
        .map(|r| r.values.clone())
        .collect();
    for def in &t.excls {
        if excl_deferred_now(eng, ctx, table, def) {
            crate::exec::deferred::queue_excl(eng, ctx.session, table, &def.name);
            continue;
        }
        check_one_excl_def(eng, ctx, &t, table, def, batch, &existing, false)?;
    }
    Ok(())
}

/// CREATE / ADD CONSTRAINT validation over the rows already in the
/// table (PG19 index_build's could-not-create 23P01).
pub(crate) fn validate_exclusion_existing(
    eng: &mut Engine,
    ctx: &StmtCtx,
    t: &Table,
    table: &str,
    def: &ExclDef,
) -> Result<(), ExecError> {
    let existing: Vec<Row> = t
        .rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        .map(|r| r.values.clone())
        .collect();
    check_one_excl_def(eng, ctx, t, table, def, &[], &existing, true)
}

/// Deferred-fire rescan: the whole table pairwise (PG19 checks the
/// queued tuples; a full rescan reaches the same verdict).
pub(crate) fn check_exclusion_table_rescan(
    eng: &mut Engine,
    ctx: &StmtCtx,
    table: &str,
    con_name: &str,
) -> Result<(), ExecError> {
    let t = match eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
    {
        Some(t) => t.clone(),
        None => return Ok(()),
    };
    let Some(def) = t.excls.iter().find(|d| d.name == con_name).cloned() else {
        return Ok(());
    };
    validate_exclusion_existing(eng, ctx, &t, table, &def)
}

/// v1.92: is this candidate index name already taken in the
/// (temp-aware) relation namespace? Mirrors PG19's
/// ChooseRelationName check, which considers indexes and tables.
fn index_name_taken(eng: &Engine, ctx: &StmtCtx, cand: &str, is_temp: bool) -> bool {
    // v2.55: `cand` may be a full storage key (schema-qualified);
    // find_index resolves it exactly. The table check uses the
    // leaf, like PG's per-schema relation namespace.
    let ix = if is_temp {
        eng.db
            .temp_indexes
            .get(&ctx.session)
            .and_then(|m| m.get(cand))
            .filter(|ix| index_visible(&ix.def, ctx.snap, &ctx.all_xids))
            .is_some()
    } else {
        eng.db.find_index(cand, ctx.snap, &ctx.all_xids).is_some()
    };
    ix || eng
        .db
        .find_table(
            cand.rsplit('.').next().unwrap_or(cand),
            ctx.snap,
            &ctx.all_xids,
            ctx.session,
        )
        .is_some()
}

/// v1.92: the datetime status of a PASSING variable's static type,
/// for the jsonpath mutability check (PG19 jspIsMutable's variable
/// case: date/time/timestamp are non-zoned, timetz/timestamptz
/// zoned, everything else non-datetime).
fn sqljson_var_dt_status(e: &Expr) -> super::jsonpath::JpDtStatus {
    use super::jsonpath::JpDtStatus;
    let named_status = |n: &str| match n {
        "date" | "time" | "timestamp" => JpDtStatus::NonZoned,
        "timetz" | "timestamptz" => JpDtStatus::Zoned,
        _ => JpDtStatus::Non,
    };
    match e {
        Expr::Cast { to, .. } => match to {
            ColType::Date | ColType::Time | ColType::Timestamp => JpDtStatus::NonZoned,
            ColType::TimeTz | ColType::Timestamptz => JpDtStatus::Zoned,
            _ => JpDtStatus::Non,
        },
        Expr::CastNamed { name, .. } => named_status(name),
        _ => JpDtStatus::Non,
    }
}

/// v1.92: does this __sqljson_* call's jsonpath make it mutable in
/// PG19's jspIsMutable sense? `args` are the desugared call's
/// arguments (doc, path, vars, ...).
fn sqljson_path_mutable(args: &[Expr]) -> bool {
    let Some(Expr::Literal(Literal::Text(p))) = args.get(1) else {
        return false;
    };
    let mut vars: Vec<(String, super::jsonpath::JpDtStatus)> = Vec::new();
    if let Some(Expr::Func { name, args: kv }) = args.get(2) {
        if name == "jsonb_build_object" || name == "__sqljson_vars" {
            for pair in kv.chunks(2) {
                if let [Expr::Literal(Literal::Text(n)), v] = pair {
                    vars.push((n.to_string(), sqljson_var_dt_status(v)));
                }
            }
        }
    }
    match super::jsonpath::parse_jsonpath(p) {
        Ok(jp) => super::jsonpath::jp_path_is_mutable(&jp, &vars),
        Err(_) => false,
    }
}

/// v1.92: PG19 DefineIndex rejects index expressions / predicates
/// that are not IMMUTABLE (42P17). Bounded port: generic volatility
/// (volatile builtins and user functions, via expr_is_volatile) plus
/// the SQL/JSON path check (jspIsMutable). Expressions containing
/// subqueries, window functions, or aggregates keep the historical
/// accept-anything behavior (PG rejects those with different
/// errors; out of scope here).
fn index_expr_is_mutable(eng: &Engine, e: &Expr) -> bool {
    let mut blocked = false;
    walk_expr(e, &mut |x| {
        if matches!(
            x,
            Expr::ScalarSub(_)
                | Expr::ArraySubquery(_)
                | Expr::InSub { .. }
                | Expr::Exists { .. }
                | Expr::Window { .. }
                | Expr::Agg { .. }
                | Expr::JsonArraySubq { .. }
        ) {
            blocked = true;
        }
    });
    if blocked {
        return false;
    }
    if expr_is_volatile(&eng.db, e) {
        return true;
    }
    let mut mutable = false;
    walk_expr(e, &mut |x| {
        if mutable {
            return;
        }
        if let Expr::Func { name, args } = x {
            if matches!(
                name.as_str(),
                "__sqljson_query" | "__sqljson_value" | "__sqljson_exists"
            ) && sqljson_path_mutable(args)
            {
                mutable = true;
            }
        }
    });
    mutable
}

// ---------------------------------------------------------------------------
// v2.29: physical child indexes for partitioned indexes. A partitioned
// index (an index on a partitioned table) has one real Index object per
// descendant relation, linked by IndexDef.parent_index (the pg_inherits
// link PG exposes). Children are built by CREATE INDEX (unless ONLY),
// PARTITION OF, and ATTACH PARTITION; an equivalent pre-existing index
// on the child is ADOPTED (linked, not duplicated), and adoption stops
// the downward recursion for that branch (PG19 DefineIndex behaviour:
// the idxpart21 case in indexing.sql).
// ---------------------------------------------------------------------------

/// v2.29: PG equivalence for index propagation/adoption: same key
/// columns (names + expression sources), uniqueness, predicate, and
/// INCLUDE set.
pub(crate) fn index_defs_equivalent(a: &IndexDef, b: &IndexDef) -> bool {
    a.col_names == b.col_names
        && a.exprs == b.exprs
        && a.unique == b.unique
        && a.predicate == b.predicate
        && a.include_names == b.include_names
        && a.nulls_not_distinct == b.nulls_not_distinct
        // v2.44: exclusion indexes must match method + operators
        // too (PG19 CompareIndexDefs compares the AM and, for
        // exclusion, the per-key operators).
        && a.gist == b.gist
        && a.exclusion == b.exclusion
        && a.excl_ops == b.excl_ops
}

/// v2.29: ChooseIndexName for a child index on `table`:
/// `<table>_<key parts>_idx`, uniquified with 1, 2, ... against
/// indexes and tables (mirrors the unnamed-CREATE INDEX rule).
pub(crate) fn choose_index_name(
    eng: &Engine,
    ctx: &StmtCtx,
    table: &str,
    key_names: &[String],
    is_temp: bool,
) -> String {
    // v2.55: the generated name is built from the table's leaf
    // name; uniqueness is judged on the schema-qualified storage
    // key (the returned name itself stays bare).
    let leaf = table.rsplit('.').next().unwrap_or(table);
    let base = format!("{}_{}_idx", leaf, key_names.join("_"));
    let mut cand = base.clone();
    let mut i = 1;
    while index_name_taken(eng, ctx, &eng.db.index_storage_key(table, &cand), is_temp) {
        cand = format!("{base}{i}");
        i += 1;
    }
    cand
}

/// v2.29: set (or clear) an index's parent link durably: permanent
/// indexes go through the DropIndex + CreateIndex write-op pair (the
/// ALTER-rebuild pattern, so WAL replay and rollback both see the new
/// definition); temp indexes mutate in place (session-local).
pub(crate) fn relink_index_parent(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    new_parent: Option<String>,
) -> Result<(), ExecError> {
    if let Some(m) = eng.db.temp_indexes.get_mut(&ctx.session) {
        if let Some(ix) = m.get_mut(name) {
            if index_visible(&ix.def, ctx.snap, &ctx.all_xids) {
                ix.def.parent_index = new_parent;
                return Ok(());
            }
        }
    }
    let Some(snapshot) = eng.db.find_index(name, ctx.snap, &ctx.all_xids).cloned() else {
        return Ok(());
    };
    if snapshot.def.parent_index == new_parent {
        return Ok(());
    }
    // v2.55: write ops and the map insertion use the storage key
    // (schema-qualified for indexes on schema-qualified tables).
    let key = eng
        .db
        .index_storage_key(&snapshot.def.table, &snapshot.def.name);
    eng.db
        .find_index_mut(name, ctx.snap, &ctx.all_xids)
        .expect("index still present; engine lock held throughout")
        .def
        .dropped_xmax = ctx.own;
    ctx.writes.push(WriteOp::DropIndex {
        name: key.clone(),
        index: snapshot.clone(),
    });
    let mut def = snapshot.def.clone();
    def.parent_index = new_parent;
    def.created_xmin = ctx.own;
    def.dropped_xmax = 0;
    let ix = Index {
        def,
        tree: snapshot.tree.clone(),
    };
    eng.db.indexes.insert(key.clone(), ix);
    ctx.writes.push(WriteOp::CreateIndex { name: key });
    Ok(())
}

/// v2.29: create (or adopt) the child of `parent_def` on `child_table`.
/// Returns `(child_def, created_new)`; `created_new` is false for an
/// adopted pre-existing index (the caller must not recurse past it).
/// `Ok(None)` when the child lacks a keyed column (not a partition
/// shape this engine can mirror — the consultative ancestor checks
/// remain the enforcement backstop there).
pub(crate) fn create_child_index(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    parent_def: &IndexDef,
    child_table: &str,
) -> Result<Option<(IndexDef, bool)>, ExecError> {
    let Some(ct) = eng
        .db
        .find_table(child_table, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(None);
    };
    // v2.36: foreign partitions never gain a physical child index
    // (PG19 DefineIndex skips them; unique parents are rejected
    // before propagation).
    if foreign_meta_key(&eng.db, child_table).is_some() {
        return Ok(None);
    }
    // Map key columns by name; expression keys keep usize::MAX.
    let mut cols: Vec<usize> = Vec::with_capacity(parent_def.cols.len());
    for (i, cn) in parent_def.col_names.iter().enumerate() {
        if parent_def.exprs.get(i).cloned().flatten().is_some() {
            cols.push(usize::MAX);
        } else {
            match ct.column_index(cn) {
                Some(p) => cols.push(p),
                None => return Ok(None),
            }
        }
    }
    let mut include_cols: Vec<usize> = Vec::with_capacity(parent_def.include_names.len());
    for cn in &parent_def.include_names {
        match ct.column_index(cn) {
            Some(p) => include_cols.push(p),
            None => return Ok(None),
        }
    }
    // Adopt an equivalent existing index instead of duplicating it.
    for cand in eng
        .db
        .visible_indexes_for(child_table, ctx.snap, &ctx.all_xids, ctx.session)
    {
        if cand.def.parent_index.is_none() && index_defs_equivalent(&cand.def, parent_def) {
            let cname = cand.def.name.clone();
            relink_index_parent(eng, ctx, &cname, Some(parent_def.name.clone()))?;
            let adopted = eng
                .db
                .find_index(&cname, ctx.snap, &ctx.all_xids)
                .or_else(|| {
                    eng.db
                        .temp_indexes
                        .get(&ctx.session)
                        .and_then(|m| m.get(&cname))
                })
                .map(|ix| ix.def.clone());
            return Ok(adopted.map(|d| (d, false)));
        }
        if cand.def.parent_index.as_deref() == Some(parent_def.name.as_str())
            && index_defs_equivalent(&cand.def, parent_def)
        {
            return Ok(Some((cand.def.clone(), false)));
        }
    }
    let is_temp = eng.db.is_temp_table(ctx.session, child_table);
    let key_names: Vec<String> = parent_def
        .col_names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            if parent_def.exprs.get(i).cloned().flatten().is_some() {
                "expr".to_string()
            } else {
                n.clone()
            }
        })
        .collect();
    let cname = choose_index_name(eng, ctx, child_table, &key_names, is_temp);
    let def = IndexDef {
        name: cname.clone(),
        table: child_table.to_string(),
        cols,
        col_names: parent_def.col_names.clone(),
        unique: parent_def.unique,
        internal: false,
        created_xmin: ctx.own,
        dropped_xmax: 0,
        desc: parent_def.desc.clone(),
        nulls_first: parent_def.nulls_first.clone(),
        exprs: parent_def.exprs.clone(),
        collates: parent_def.collates.clone(),
        opclasses: parent_def.opclasses.clone(),
        predicate: parent_def.predicate.clone(),
        planner_usable: parent_def.planner_usable,
        nulls_not_distinct: parent_def.nulls_not_distinct,
        parent_index: Some(parent_def.name.clone()),
        include_names: parent_def.include_names.clone(),
        include_cols,
        without_overlaps: parent_def.without_overlaps,
        gist: parent_def.gist,
        exclusion: parent_def.exclusion,
        excl_ops: parent_def.excl_ops.clone(),
        invalid: false,
    };
    let mut ix = Index::new(def.clone());
    if def.planner_usable {
        for r in &ct.rows {
            let key = ix.key_for(&r.values);
            ix.insert(key, r.id);
        }
        if def.unique {
            // Liveness mirrors exec_create_index's build check,
            // except rows deleted by THIS transaction count as dead
            // (PG: your own deletes are invisible to you; the child
            // index and the delete live and die in the same txn, so
            // no abort can resurrect a conflict).
            for (key, ids) in &ix.tree {
                if !def.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                    continue;
                }
                let mut live = 0u32;
                for &id in ids {
                    let dead = match ct.row_pos(id) {
                        Some(pos) => {
                            let r = &ct.rows[pos];
                            r.xmax != 0 && (r.xmax == ctx.own || eng.xid_committed(r.xmax))
                        }
                        None => true,
                    };
                    if !dead {
                        live += 1;
                        if live >= 2 {
                            return Err(unique_violation_err(&cname));
                        }
                    }
                }
            }
        }
    }
    if is_temp {
        eng.db
            .temp_indexes
            .entry(ctx.session)
            .or_default()
            .insert(cname.clone(), ix);
        ctx.writes.push(WriteOp::CreateTempIndex {
            session: ctx.session,
            name: cname.clone(),
        });
    } else {
        // v2.55: schema-qualified storage key (see create_constraint_index).
        let key = eng.db.index_storage_key(child_table, &cname);
        eng.db.indexes.insert(key.clone(), ix);
        ctx.writes.push(WriteOp::CreateIndex { name: key });
    }
    Ok(Some((def, true)))
}

/// v2.29: propagate `parent_def` (an index on `parent_table`) into the
/// subtree rooted at `child_table`: create/adopt the child there, and
/// recurse only through newly created children.
pub(crate) fn propagate_index_subtree(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    parent_def: &IndexDef,
    child_table: &str,
) -> Result<(), ExecError> {
    let Some((child_def, created_new)) = create_child_index(eng, ctx, parent_def, child_table)?
    else {
        return Ok(());
    };
    if !created_new {
        return Ok(());
    }
    let grandchildren: Vec<String> = eng
        .db
        .find_table(child_table, ctx.snap, &ctx.all_xids, ctx.session)
        .and_then(|t| t.partition.as_ref().map(|p| p.children.clone()))
        .unwrap_or_default();
    for g in grandchildren {
        propagate_index_subtree(eng, ctx, &child_def, &g)?;
    }
    Ok(())
}

/// v2.29: every non-internal index on `parent_table` gains physical
/// children in the subtree rooted at `child_table` (PARTITION OF /
/// ATTACH PARTITION entry point).
pub(crate) fn propagate_parent_indexes(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    parent_table: &str,
    child_table: &str,
) -> Result<(), ExecError> {
    let defs: Vec<IndexDef> = eng
        .db
        .visible_indexes_for(parent_table, ctx.snap, &ctx.all_xids, ctx.session)
        .into_iter()
        .filter(|ix| !ix.def.internal)
        .map(|ix| ix.def.clone())
        .collect();
    for def in defs {
        propagate_index_subtree(eng, ctx, &def, child_table)?;
    }
    Ok(())
}

/// v2.29: all index names in the family rooted at `root` (root first,
/// then descendants breadth-first) across the permanent map and this
/// session's temp map.
pub(crate) fn index_family_names(eng: &Engine, ctx: &StmtCtx, root: &str) -> Vec<String> {
    let mut out = vec![root.to_string()];
    let mut i = 0;
    while i < out.len() {
        let cur = out[i].clone();
        let mut kids: Vec<String> = eng
            .db
            .indexes
            .values()
            .filter(|ix| {
                ix.def.parent_index.as_deref() == Some(cur.as_str())
                    && index_visible(&ix.def, ctx.snap, &ctx.all_xids)
            })
            .map(|ix| ix.def.name.clone())
            .collect();
        if let Some(m) = eng.db.temp_indexes.get(&ctx.session) {
            kids.extend(
                m.values()
                    .filter(|ix| {
                        ix.def.parent_index.as_deref() == Some(cur.as_str())
                            && index_visible(&ix.def, ctx.snap, &ctx.all_xids)
                    })
                    .map(|ix| ix.def.name.clone()),
            );
        }
        kids.sort();
        for k in kids {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        i += 1;
    }
    out
}

/// v2.70 (D2): revalidate a stored invalid index's expressions
/// against its table's visible rows (REINDEX of a CIC leftover):
/// the first class-22 data error is returned; anything else is
/// ignored, mirroring the CREATE-time validation pass.
pub(crate) fn revalidate_index_exprs(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    def: &IndexDef,
) -> Result<(), ExecError> {
    let Some(t) = eng
        .db
        .find_table(&def.table, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(());
    };
    let mut expr_objs: Vec<crate::sql::Expr> = Vec::new();
    for e in def.exprs.iter().flatten() {
        if let Ok(parsed) = crate::sql::parse_expr_str(e) {
            expr_objs.push(parsed);
        }
    }
    if let Some(pred) = &def.predicate {
        if let Ok(parsed) = crate::sql::parse_expr_str(pred) {
            expr_objs.push(parsed);
        }
    }
    if expr_objs.is_empty() {
        return Ok(());
    }
    let schema: Vec<QCol> = t
        .columns
        .iter()
        .map(|(n, ty)| QCol {
            qual: String::new(),
            name: n.clone(),
            ty: ty.clone(),
            hidden: false,
            src_ord: 0,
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
        hashed_exists: std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::new())),
        immutable_fn_cache: std::rc::Rc::new(std::cell::RefCell::new(
            std::collections::HashMap::new(),
        )),
        plan_fold_memo: std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::new())),
        hashed_in: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
        pending_updates: None,
        write: None,
    };
    for r in &t.rows {
        if !crate::storage::row_visible(r, ctx.snap, &ctx.all_xids) {
            continue;
        }
        for e in &expr_objs {
            let frame = Scope {
                schema: &schema,
                row: &r.values,
                prov: None,
            };
            if let Err(err) = eval_expr(&mut q, &[frame], e) {
                if err.code.starts_with("22") {
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

/// v2.70 (D2): set/clear an index's runtime-only invalid flag
/// in place (permanent map by storage key or bare name; temp map
/// by name).
pub(crate) fn set_index_invalid(eng: &mut Engine, ctx: &StmtCtx, name: &str, invalid: bool) {
    if let Some(ix) = eng.db.indexes.values_mut().find(|ix| ix.def.name == name) {
        ix.def.invalid = invalid;
        return;
    }
    if let Some(m) = eng.db.temp_indexes.get_mut(&ctx.session) {
        if let Some(ix) = m.get_mut(name) {
            ix.def.invalid = invalid;
        }
    }
}

pub(crate) fn exec_create_index(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    table: &str,
    columns: &[IndexColSpec],
    unique: bool,
    if_not_exists: bool,
    predicate: Option<&str>,
    // v2.08: NULLS NOT DISTINCT.
    nulls_not_distinct: bool,
    // v2.29: CONCURRENTLY / ON ONLY / INCLUDE columns.
    concurrently: bool,
    only: bool,
    include: &[String],
    // v2.31: USING gist (catalog-only index).
    gist: bool,
    // v2.44: the access method name (INCLUDE validation).
    method: &str,
    // v2.71: `WITH (...)` reloptions as written.
    reloptions: &[(String, String)],
) -> Result<ExecResult, ExecError> {
    // v2.71: PG19 validates index reloptions at DefineIndex time
    // and stores them in pg_class.reloptions.
    let normalized_reloptions = crate::exec::alter::validate_reloption_list(reloptions, true)?;
    // v0.11: indexing a table needs its owner (or a superuser).
    require_table_owner(eng, ctx, table)?;
    // v2.44: PG19 DefineIndex (indexcmds.c) — INCLUDE columns
    // require amcaninclude; gin/hash/brin cannot include (0A000).
    // (hash/brin are rejected earlier by the parser in this
    // engine; gin reaches here.)
    if !include.is_empty() && matches!(method, "gin" | "hash" | "brin") {
        return Err(exec_err(
            "0A000",
            format!(
                "access method \"{}\" does not support included columns",
                method
            ),
        ));
    }
    // v2.36: PG19 DefineIndex — indexes are not supported on
    // foreign tables (42809 + DETAIL).
    if foreign_meta_key(&eng.db, table).is_some() {
        let base = table.rsplit('.').next().unwrap_or(table);
        let mut e = exec_err(
            "42809",
            format!("cannot create index on relation \"{}\"", base),
        );
        e.detail = Some("This operation is not supported for foreign tables.".to_string());
        return Err(e);
    }
    // v2.36: PG19 DefineIndex — a UNIQUE index on a partitioned
    // table whose subtree contains foreign tables is rejected.
    if unique {
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned();
        if let Some(t) = t {
            if t.partition.as_ref().is_some_and(|p| p.is_partitioned)
                && subtree_has_foreign(&eng.db, ctx.snap, ctx.own, ctx.session, table)
            {
                let base = table.rsplit('.').next().unwrap_or(table);
                return Err(unique_index_foreign_err(base));
            }
        }
    }
    // v2.31: PG19 indexcmds.c — GiST does not support unique indexes.
    if gist && unique {
        return Err(exec_err(
            "0A000",
            "access method \"gist\" does not support unique indexes",
        ));
    }
    // v2.16: PG19 ComputeIndexAttrs — COLLATE on an index element
    // whose column type has no collation is 42804 (parse_type.c
    // rule, same as column definitions).
    {
        if let Some(t) = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        {
            for c in columns.iter() {
                if c.collate.is_none() {
                    continue;
                }
                if let Some(col_name) = &c.name {
                    if let Some((_, ct)) = t.columns.iter().find(|(n, _)| n == col_name) {
                        let named = t
                            .composite_types
                            .get(
                                t.columns
                                    .iter()
                                    .position(|(n, _)| n == col_name)
                                    .unwrap_or(0),
                            )
                            .cloned()
                            .flatten();
                        if !crate::sql::col_type_collatable(ct, named.as_deref()) {
                            return Err(exec_err(
                                "42804",
                                format!(
                                    "collations are not supported by type {}",
                                    crate::sql::col_type_pg_name(ct, named.as_deref())
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }
    // v2.21: element collation validation — COLLATE names must
    // resolve (42704), expression elements are derived against
    // the table (COLLATE on a non-collatable element is 42804,
    // including the parenthesized form the bare-column check
    // above cannot see), and pattern opclasses reject
    // nondeterministic element collations.
    if let Some(t) = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    {
        let cctx = crate::exec::collate::CollCtx::from_stmt(eng, ctx);
        crate::exec::collate::validate_index_collations(&cctx, table, &t, columns)?;
    }
    // v1.96: USAGE on cast targets inside index expressions and the
    // predicate (PG19 parse-time type check).
    for c in columns.iter() {
        if let Some(src) = &c.expr {
            if let Ok(e) = crate::sql::parse_expr_str(src) {
                check_expr_cast_usages(eng, ctx, &e)?;
            }
        }
    }
    if let Some(src) = predicate {
        if let Ok(e) = crate::sql::parse_expr_str(src) {
            check_expr_cast_usages(eng, ctx, &e)?;
        }
    }
    // v0.87: temp tables use the session-local temp index map.
    let is_temp = eng.db.is_temp_table(ctx.session, table);
    // v1.92: PG19 checks expression/predicate immutability while
    // defining the index (before the catalog insertion that reports
    // duplicate names).
    for c in columns.iter() {
        if let Some(src) = &c.expr {
            if let Ok(e) = crate::sql::parse_expr_str(src) {
                if index_expr_is_mutable(eng, &e) {
                    return Err(exec_err(
                        "42P17",
                        "functions in index expression must be marked IMMUTABLE",
                    ));
                }
            }
        }
    }
    if let Some(pred) = predicate {
        if let Ok(e) = crate::sql::parse_expr_str(pred) {
            if index_expr_is_mutable(eng, &e) {
                return Err(exec_err(
                    "42P17",
                    "functions in index predicate must be marked IMMUTABLE",
                ));
            }
        }
    }
    // v1.92: an omitted name is generated like PG19's
    // ChooseIndexName + ChooseRelationName: <table>_<keyparts>_idx,
    // with 1, 2, ... appended until the name is free.
    // v2.55: the name is built from the table's leaf name and
    // uniqueness is judged within the table's schema (the storage
    // key); an explicitly qualified index name contributes only
    // its leaf (the index lives in the table's schema in PG19).
    let generated_name: String;
    let leaf_name: &str = name.rsplit('.').next().unwrap_or(name);
    let name: &str = if name.is_empty() {
        let key_part: Vec<String> = columns
            .iter()
            .map(|c| c.name.clone().unwrap_or_else(|| "expr".to_string()))
            .collect();
        let leaf = table.rsplit('.').next().unwrap_or(table);
        let base = format!("{}_{}_idx", leaf, key_part.join("_"));
        let mut cand = base.clone();
        let mut i = 1;
        while index_name_taken(eng, ctx, &eng.db.index_storage_key(table, &cand), is_temp) {
            cand = format!("{base}{i}");
            i += 1;
        }
        generated_name = cand;
        &generated_name
    } else {
        leaf_name
    };
    // v2.55: the permanent-map storage key for this index.
    let storage_key = eng.db.index_storage_key(table, name);
    // v2.71: record the index's reloptions under both its leaf
    // name (the pg_class rendering key) and its storage key.
    if !normalized_reloptions.is_empty() {
        crate::exec::alter::record_create_rel_reloptions(&mut eng.db, name, &normalized_reloptions);
        if storage_key != name {
            crate::exec::alter::record_create_rel_reloptions(
                &mut eng.db,
                &storage_key,
                &normalized_reloptions,
            );
        }
    }
    let exists = if is_temp {
        eng.db
            .temp_indexes
            .get(&ctx.session)
            .and_then(|m| m.get(name))
            .filter(|ix| index_visible(&ix.def, ctx.snap, &ctx.all_xids))
            .is_some()
    } else {
        eng.db
            .find_index(&storage_key, ctx.snap, &ctx.all_xids)
            .is_some()
    };
    if exists {
        if if_not_exists {
            return Ok(ExecResult::Command {
                tag: "CREATE INDEX".to_string(),
            });
        }
        return Err(exec_err(
            "42P07",
            format!("relation \"{}\" already exists", name),
        ));
    }
    // v1.96 finishing pass: indexes on materialized views. The
    // view's output schema and current rows are computed once,
    // here, and used for column resolution and the initial build
    // (matview rows are otherwise computed lazily at scan time).
    let mut mv_col_names: Option<Vec<String>> = None;
    let mut mv_rows: Option<Vec<crate::storage::Row>> = None;
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
    {
        if let Some(v) = eng
            .db
            .find_view(table, ctx.snap, ctx.own)
            .filter(|v| v.matview)
            .cloned()
        {
            let stmt = parse_statement(&v.query).map_err(sql_err)?;
            if let Stmt::Select(sel) = stmt {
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
                let out = run_select(&mut q, &sel, &[])?;
                mv_col_names = Some(
                    out.columns
                        .iter()
                        .enumerate()
                        .map(|(i, (cn, _))| {
                            v.col_aliases.get(i).cloned().unwrap_or_else(|| cn.clone())
                        })
                        .collect(),
                );
                mv_rows = Some(out.rows.iter().map(|r| r.clone()).collect());
            }
        }
    }
    // v0.88: expression / partial indexes are catalog-only for now: the
    // v0.88 planner has no expression evaluation or predicate
    // implication, so they are stored but never built, maintained, or
    // consulted by a scan path.
    let planner_usable = !gist && predicate.is_none() && columns.iter().all(|c| c.expr.is_none());
    // Resolve the table and plain columns (immutable borrows only).
    // Expression key columns carry usize::MAX (no single position).
    let (cols, col_names, descs, nulls_firsts, exprs) = {
        let table_col_names: Vec<String> = match &mv_col_names {
            Some(names) => names.clone(),
            None => eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?
                .columns
                .iter()
                .map(|(n, _)| n.clone())
                .collect(),
        };
        let t = &table_col_names;
        let mut cols = Vec::with_capacity(columns.len());
        let mut col_names = Vec::with_capacity(columns.len());
        let mut descs = Vec::with_capacity(columns.len());
        let mut nulls_firsts = Vec::with_capacity(columns.len());
        let mut exprs = Vec::with_capacity(columns.len());
        let mut seen = Vec::with_capacity(columns.len());
        for c in columns {
            match (&c.name, &c.expr) {
                (Some(n), None) => {
                    let pos = t.iter().position(|cn| cn == n).ok_or_else(|| {
                        exec_err(
                            "42703",
                            format!("column \"{}\" of relation \"{}\" does not exist", n, table),
                        )
                    })?;
                    // v2.49: PG19 ComputeIndexAttrs has no
                    // duplicate-column check for CREATE INDEX — a
                    // column may appear twice with different
                    // opclasses (create_index dupindexcols: (f1, id,
                    // f1 text_pattern_ops)); the 42701 check that
                    // used to live here was invented, not PG's.
                    seen.push(pos);
                    cols.push(pos);
                    col_names.push(n.clone());
                }
                (None, Some(e)) => {
                    cols.push(usize::MAX);
                    col_names.push(e.clone());
                }
                _ => {
                    return Err(exec_err(
                        "42601",
                        "syntax error: malformed index key".to_string(),
                    ));
                }
            }
            descs.push(c.desc);
            nulls_firsts.push(c.nulls_first);
            exprs.push(c.expr.clone());
        }
        if cols.is_empty() {
            return Err(exec_err(
                "42601",
                "syntax error: index requires at least one column".to_string(),
            ));
        }
        (cols, col_names, descs, nulls_firsts, exprs)
    };
    // v2.29 (schedule adjudication): PG builds an expression index
    // over the existing rows, so a per-row DATA error (the indexing
    // suite's (a/b) with b = 0 -> 22012) fails the CREATE. Expression
    // indexes are catalog-only in this engine (never built), so
    // without this pass the statement silently succeeded. Evaluate
    // every expression element and the predicate against each
    // snapshot-visible row; only class-22 (data exception) errors
    // abort the CREATE — name-resolution and function-capability
    // errors (whole-row vars 42703, UDF RAISE P0001, ...) belong to
    // the catalog-only model and are ignored, matching how the
    // engine treats expression indexes everywhere else. (For
    // CONCURRENTLY, PG additionally leaves an invalid index behind
    // on a data error — modeled since v2.70 (D2) at the error site
    // below.)
    if mv_rows.is_none() && exprs.iter().any(|e| e.is_some()) {
        if let Some(t) = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned()
        {
            let mut expr_objs: Vec<crate::sql::Expr> = Vec::new();
            for e in exprs.iter().flatten() {
                if let Ok(parsed) = crate::sql::parse_expr_str(e) {
                    expr_objs.push(parsed);
                }
            }
            if let Some(pred) = predicate {
                if let Ok(parsed) = crate::sql::parse_expr_str(pred) {
                    expr_objs.push(parsed);
                }
            }
            if !expr_objs.is_empty() {
                let schema: Vec<QCol> = t
                    .columns
                    .iter()
                    .map(|(n, ty)| QCol {
                        qual: String::new(),
                        name: n.clone(),
                        ty: ty.clone(),
                        hidden: false,
                        src_ord: 0,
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
                for r in &t.rows {
                    if !crate::storage::row_visible(r, ctx.snap, &ctx.all_xids) {
                        continue;
                    }
                    for e in &expr_objs {
                        let frame = Scope {
                            schema: &schema,
                            row: &r.values,
                            prov: None,
                        };
                        if let Err(err) = eval_expr(&mut q, &[frame], e) {
                            if err.code.starts_with("22") {
                                // v2.70 (D2): PG19 CREATE INDEX
                                // CONCURRENTLY leaves an INVALID
                                // index behind on a data error (the
                                // catalog row is committed by CIC's
                                // own transactions). Model it as a
                                // direct map insertion with NO write
                                // op: the failing statement's abort
                                // must not undo it, and the invalid
                                // flag is runtime-only (see
                                // IndexDef::invalid).
                                if concurrently {
                                    let n = cols.len();
                                    let def = IndexDef {
                                        name: name.to_string(),
                                        table: table.to_string(),
                                        cols: cols.clone(),
                                        col_names: col_names.clone(),
                                        unique,
                                        internal: false,
                                        created_xmin: ctx.write_xid,
                                        dropped_xmax: 0,
                                        desc: descs.clone(),
                                        nulls_first: nulls_firsts.clone(),
                                        exprs: exprs.clone(),
                                        collates: vec![None; n],
                                        opclasses: vec![None; n],
                                        predicate: predicate.map(|s| s.to_string()),
                                        planner_usable: false,
                                        nulls_not_distinct: nulls_not_distinct,
                                        parent_index: None,
                                        include_names: include.to_vec(),
                                        include_cols: Vec::new(),
                                        without_overlaps: false,
                                        gist,
                                        exclusion: false,
                                        excl_ops: Vec::new(),
                                        invalid: true,
                                    };
                                    let ix = Index::new(def);
                                    if is_temp {
                                        eng.db
                                            .temp_indexes
                                            .entry(ctx.session)
                                            .or_default()
                                            .insert(name.to_string(), ix);
                                    } else {
                                        eng.db.indexes.insert(storage_key.clone(), ix);
                                    }
                                }
                                return Err(err);
                            }
                        }
                    }
                }
            }
        }
    }
    // v2.29: INCLUDE columns resolve against the same column list
    // (42703 when missing, like key columns).
    let include_cols: Vec<usize> = {
        let table_col_names: Vec<String> = match &mv_col_names {
            Some(names) => names.clone(),
            None => eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .map(|t| t.columns.iter().map(|(n, _)| n.clone()).collect())
                .unwrap_or_default(),
        };
        let mut out = Vec::with_capacity(include.len());
        for n in include {
            let pos = table_col_names
                .iter()
                .position(|cn| cn == n)
                .ok_or_else(|| {
                    exec_err(
                        "42703",
                        format!("column \"{}\" of relation \"{}\" does not exist", n, table),
                    )
                })?;
            out.push(pos);
        }
        out
    };
    // v2.29: PG19 DefineIndex — a UNIQUE index on a partitioned
    // table must include every partition-key column among its key
    // columns (indexcmds.c, ERRCODE_FEATURE_NOT_SUPPORTED).
    if unique {
        if let Some(t) = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        {
            if t.partition.as_ref().is_some_and(|p| p.is_partitioned) {
                // Plain-column partition keys must all appear among
                // the index's key column names (expression keys can
                // never satisfy the rule, like PG).
                let part = t.partition.as_ref().expect("partitioned");
                let lacks = part.key.iter().any(|k| match &k.expr {
                    Some(_) => true,
                    None => {
                        let kname = t.columns.get(k.col).map(|(n, _)| n.as_str());
                        !kname.is_some_and(|kn| col_names.iter().any(|n| n == kn))
                    }
                });
                if lacks {
                    return Err(exec_err(
                        "0A000",
                        "UNIQUE constraint on partitioned table must include all partitioning columns"
                            .to_string(),
                    ));
                }
            }
        }
    }
    // v2.29: CREATE INDEX CONCURRENTLY on a partitioned table is
    // rejected like PG19 (indexcmds.c DefineIndex).
    if concurrently {
        let partitioned = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.is_partitioned));
        if partitioned {
            return Err(exec_err(
                "0A000",
                format!(
                    "cannot create index on partitioned table \"{}\" concurrently",
                    table
                ),
            ));
        }
    }
    // v1.99: per-key collation / operator class from the specs.
    let (collates, opclasses): (Vec<Option<String>>, Vec<Option<String>>) = columns
        .iter()
        .map(|c| (c.collate.clone(), c.opclass.clone()))
        .unzip();
    let mut ix = Index::new(IndexDef {
        name: name.to_string(),
        table: table.to_string(),
        cols,
        col_names,
        unique,
        internal: false,
        created_xmin: ctx.write_xid,
        dropped_xmax: 0,
        desc: descs,
        nulls_first: nulls_firsts,
        exprs,
        collates,
        opclasses,
        predicate: predicate.map(|s| s.to_string()),
        planner_usable,
        nulls_not_distinct,
        parent_index: None,
        include_names: include.to_vec(),
        include_cols,
        without_overlaps: false,
        gist,
        exclusion: false,
        excl_ops: Vec::new(),
        invalid: false,
    });
    if planner_usable && mv_rows.is_some() {
        // Matview build: keys come from the rows computed above;
        // entry ids are positional (the planner never scans a
        // matview through its indexes in this engine).
        let rows = mv_rows.as_ref().expect("checked");
        for (i, vals) in rows.iter().enumerate() {
            let key = ix.key_for(vals);
            ix.insert(key, i as u64);
        }
        if unique {
            for (key, ids) in &ix.tree {
                if !nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                    continue;
                }
                if ids.len() >= 2 {
                    return Err(unique_violation_err(name));
                }
            }
        }
    }
    if planner_usable && mv_rows.is_none() {
        // Build + backfill from every version of the visible table
        // version; visibility is resolved at scan time, so uncommitted
        // and dead versions get entries too (like Postgres' heap/index
        // split). v0.88: the tree is always built in canonical ascending
        // order (NULLs high), even for DESC keys — the DESC flags are
        // catalog fidelity; the ORDER BY fast path only trusts
        // all-ascending indexes.
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible; engine lock held throughout");
        for r in &t.rows {
            let key = ix.key_for(&r.values);
            ix.insert(key, r.id);
        }
        if unique {
            // A duplicate among versions that could still become visible
            // fails the CREATE, like Postgres. Conservative: versions deleted
            // only by still-active transactions (or by us) count as live.
            for (key, ids) in &ix.tree {
                if !nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                    continue;
                }
                let mut live = 0u32;
                for &id in ids {
                    let dead = match t.row_pos(id) {
                        Some(pos) => {
                            let r = &t.rows[pos];
                            r.xmax != 0 && r.xmax != ctx.own && eng.xid_committed(r.xmax)
                        }
                        None => true, // vacuumed away: cannot conflict
                    };
                    if !dead {
                        live += 1;
                        if live >= 2 {
                            return Err(unique_violation_err(name));
                        }
                    }
                }
            }
        }
    }
    // v2.25: CREATE UNIQUE INDEX on a partitioned table builds a
    // child index on every leaf in PG19; a leaf already holding
    // duplicate keys fails the CREATE with 23505 naming the child
    // index. This engine creates no child objects (enforcement is
    // consultative — see ancestor_unique_indexes), but the build-time
    // validation is real.
    if unique && planner_usable && mv_rows.is_none() && !is_temp {
        let partitioned = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.is_partitioned));
        if partitioned {
            let leaves = collect_partition_leaves(&eng.db, table, ctx.snap, ctx.own, ctx.session);
            for leaf in &leaves {
                let Some(lt) = eng
                    .db
                    .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                else {
                    continue;
                };
                let mapped: Option<Vec<usize>> = ix
                    .def
                    .col_names
                    .iter()
                    .map(|n| lt.column_index(n))
                    .collect();
                let Some(lcols) = mapped else { continue };
                if leaf_within_dup(
                    &eng.db,
                    leaf,
                    &lcols,
                    nulls_not_distinct,
                    ctx.snap,
                    &ctx.all_xids,
                    ctx.session,
                ) {
                    return Err(unique_violation_err(&ancestor_index_report_name(
                        &eng.db,
                        table,
                        &ix.def,
                        leaf,
                        ctx.snap,
                        &ctx.all_xids,
                        ctx.session,
                    )));
                }
            }
        }
    }
    // `t`'s borrow ends at its last use above; the insert below needs
    // `eng.db` mutably.
    if is_temp {
        eng.db
            .temp_indexes
            .entry(ctx.session)
            .or_default()
            .insert(name.to_string(), ix.clone());
        ctx.writes.push(WriteOp::CreateTempIndex {
            session: ctx.session,
            name: name.to_string(),
        });
    } else {
        // v2.55: insert under the schema-qualified storage key.
        eng.db.indexes.insert(storage_key.clone(), ix.clone());
        ctx.writes.push(WriteOp::CreateIndex { name: storage_key });
    }
    // v2.29: a partitioned index gains a physical child index on
    // every descendant relation (unless created ON ONLY). The v2.25
    // consultative validation above stays as the pre-insert check;
    // the children created here are real, maintained Index objects.
    if !only && mv_rows.is_none() {
        let partitioned = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.is_partitioned));
        if partitioned {
            let children: Vec<String> = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .and_then(|t| t.partition.as_ref().map(|p| p.children.clone()))
                .unwrap_or_default();
            for child in children {
                propagate_index_subtree(eng, ctx, &ix.def, &child)?;
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "CREATE INDEX".to_string(),
    })
}

/// v2.16: `ALTER INDEX [IF EXISTS] name <action>` (PG19).
/// RENAME is a real registry rename (Drop+Create WriteOp pair);
/// a same-named UNIQUE/PK constraint on the index's table renames
/// with it (PG keeps them in lockstep). Statistics targets,
/// reloptions and tablespace are validated and accepted — the
/// planner consumes none of them. v2.29: ATTACH PARTITION is a real
/// link now — IndexDef.parent_index records the parent index (the
/// pg_inherits edge), validated against PG19's checks.

/// v2.16: validate ALTER INDEX reloptions (shared SET / RESET).
fn validate_index_reloptions(pairs: &[(String, String)]) -> Result<(), ExecError> {
    for (opt, val) in pairs {
        let kind = pg_reloption_kind(opt).or(match opt.as_str() {
            "fastupdate" | "deduplicate_items" => Some("bool"),
            "gin_pending_list_limit" => Some("int"),
            _ => None,
        });
        match kind {
            Some("bool") => {
                if !val.is_empty() && parse_reloption_bool(val).is_none() {
                    return Err(exec_err(
                        "22023",
                        format!(
                            "invalid value for boolean reloption \"{}\": \"{}\"",
                            opt, val
                        ),
                    ));
                }
            }
            Some("int") => {
                if !val.is_empty() && val.parse::<i64>().is_err() {
                    return Err(exec_err(
                        "22023",
                        format!(
                            "invalid value for integer reloption \"{}\": \"{}\"",
                            opt, val
                        ),
                    ));
                }
            }
            Some(_) => {
                if !val.is_empty() && val.parse::<f64>().is_err() {
                    return Err(exec_err(
                        "22023",
                        format!("invalid value for real reloption \"{}\": \"{}\"", opt, val),
                    ));
                }
            }
            None => {
                return Err(exec_err(
                    "22023",
                    format!("unrecognized parameter \"{}\"", opt),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn exec_alter_index(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_exists: bool,
    action: &crate::sql::AlterIndexAction,
) -> Result<ExecResult, ExecError> {
    // v2.67: pg_locks bookkeeping (PG19: renaming an index takes
    // ShareUpdateExclusiveLock on it; the table/view fallback inside
    // records AccessExclusiveLock itself).
    let r = exec_alter_index_inner(eng, ctx, name, if_exists, action);
    if r.is_ok() {
        use crate::sql::AlterIndexAction as AIA;
        let (target, mode) = match action {
            AIA::RenameTo { new_name } => (new_name.as_str(), LOCK_SHARE_UPDATE_EXCLUSIVE),
            _ => (name, LOCK_SHARE_UPDATE_EXCLUSIVE),
        };
        if let Some(oid) = lock_relation_oid(&eng.db, ctx.snap, ctx.own, ctx.session, target) {
            record_relation_lock(ctx.session, ctx.own, oid, mode);
        }
    }
    r
}

fn exec_alter_index_inner(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_exists: bool,
    action: &crate::sql::AlterIndexAction,
) -> Result<ExecResult, ExecError> {
    use crate::sql::AlterIndexAction;
    let found = eng
        .db
        .find_index(name, ctx.snap, &ctx.all_xids)
        .cloned()
        .or_else(|| {
            eng.db
                .temp_indexes
                .get(&ctx.session)
                .and_then(|m| m.get(name))
                .cloned()
        });
    let Some(ix) = found else {
        if if_exists {
            return Ok(ExecResult::Command {
                tag: "ALTER INDEX".to_string(),
            });
        }
        // v2.67: PG19's ALTER INDEX ... RENAME TO goes through
        // RenameRelation, which accepts ANY relation kind (the
        // regress suite renames tables this way). Fall back to the
        // relation rename path for tables and views.
        if let AlterIndexAction::RenameTo { new_name } = action {
            if eng
                .db
                .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                .is_some()
                || eng.db.find_view(name, ctx.snap, ctx.own).is_some()
            {
                let r = alter_rename_to(eng, ctx, name, new_name);
                if r.is_ok() {
                    if let Some(oid) =
                        lock_relation_oid(&eng.db, ctx.snap, ctx.own, ctx.session, new_name)
                    {
                        record_relation_lock(ctx.session, ctx.own, oid, LOCK_ACCESS_EXCLUSIVE);
                    }
                }
                return r;
            }
        }
        return Err(exec_err(
            "42P01",
            format!("relation \"{}\" does not exist", name),
        ));
    };
    match action {
        AlterIndexAction::RenameTo { new_name } => {
            // v2.16: PG19 ownership — renaming an index requires
            // owning it (the parent table's owner), 42501 otherwise.
            if let Some(parent) =
                eng.db
                    .find_table(&ix.def.table, ctx.snap, &ctx.all_xids, ctx.session)
            {
                if parent.owner != ctx.role
                    && !crate::storage::is_superuser_snap(&eng.db, ctx.role, ctx.snap, ctx.own)
                {
                    return Err(exec_err(
                        "42501",
                        format!("must be owner of index {}", name),
                    ));
                }
            }
            if new_name != name {
                let clash = eng
                    .db
                    .find_index(new_name, ctx.snap, &ctx.all_xids)
                    .is_some()
                    || eng
                        .db
                        .find_table(new_name, ctx.snap, &ctx.all_xids, ctx.session)
                        .is_some()
                    || eng.db.find_view(new_name, ctx.snap, ctx.own).is_some();
                if clash {
                    return Err(exec_err(
                        "42P07",
                        format!("relation \"{}\" already exists", new_name),
                    ));
                }
                // Constraint lockstep: rename a same-named UNIQUE /
                // PK constraint on the index's table first (the
                // table swap), then the index itself.
                let table = ix.def.table.clone();
                if let Some(t) = eng
                    .db
                    .find_table(&table, ctx.snap, &ctx.all_xids, ctx.session)
                    .cloned()
                {
                    let backed = t.uniques.iter().any(|u| &u.name == name)
                        || t.pkey.as_ref().is_some_and(|p| &p.name == name);
                    if backed {
                        let mut next = t.clone();
                        for u in next.uniques.iter_mut() {
                            if &u.name == name {
                                u.name = new_name.clone();
                            }
                        }
                        if let Some(p) = next.pkey.as_mut() {
                            if &p.name == name {
                                p.name = new_name.clone();
                            }
                        }
                        alter_swap(eng, ctx, &table, None, next, None)?;
                    }
                }
                rename_index_internal(eng, ctx, name, new_name)?;
                for v in eng.db.cluster_marks.values_mut() {
                    if v == name {
                        *v = new_name.clone();
                    }
                }
            }
        }
        AlterIndexAction::SetStatistics { column, target } => {
            // PG19 ATExecSetStatistics on an index: only expression
            // columns carry a statistics target.
            if *column == 0 {
                return Err(exec_err(
                    "42601",
                    "column number must be in range from 1 to 32767".to_string(),
                ));
            }
            if *target < -1 || *target > 10000 {
                return Err(exec_err(
                    "22023",
                    format!("statistics target {} is out of range", target),
                ));
            }
            let ncols = ix.def.col_names.len() as u32;
            if *column > ncols {
                return Err(exec_err(
                    "42703",
                    format!(
                        "column number {} of relation \"{}\" does not exist",
                        column, name
                    ),
                ));
            }
            let ci = (*column as usize) - 1;
            if ix.def.exprs.get(ci).cloned().flatten().is_none() {
                return Err(exec_err(
                    "0A000",
                    format!(
                        "cannot alter statistics on non-expression column \"{}\" of index \"{}\"",
                        ix.def.col_names.get(ci).cloned().unwrap_or_default(),
                        name
                    ),
                ));
            }
            // v2.62: record the target (previously validated and
            // discarded) so pg_attribute.attstattarget and ANALYZE's
            // index-expression statistics can consult it.
            let targets = eng
                .db
                .index_stattargets
                .entry(name.to_string())
                .or_default();
            if targets.len() <= ci {
                targets.resize(ci + 1, -1);
            }
            targets[ci] = *target;
        }
        AlterIndexAction::SetOptions { options } => {
            // v2.71: validate with the unified PG19 validator and
            // store the result for pg_class.reloptions.
            let normalized = crate::exec::alter::validate_reloption_list(options, true)?;
            crate::exec::alter::apply_set_rel_reloptions(&mut eng.db, name, &normalized);
            let skey = eng.db.index_storage_key(&ix.def.table, name);
            if skey != name {
                crate::exec::alter::apply_set_rel_reloptions(&mut eng.db, &skey, &normalized);
            }
        }
        AlterIndexAction::ResetOptions { options } => {
            let pairs: Vec<(String, String)> =
                options.iter().map(|o| (o.clone(), String::new())).collect();
            validate_index_reloptions(&pairs)?;
            // v2.71: remove the named options from the stored list.
            crate::exec::alter::apply_reset_rel_reloptions(&mut eng.db, name, options)?;
            let skey = eng.db.index_storage_key(&ix.def.table, name);
            if skey != name {
                crate::exec::alter::apply_reset_rel_reloptions(&mut eng.db, &skey, options)?;
            }
        }
        AlterIndexAction::SetTablespace { tablespace } => {
            // Tablespaces are not modeled as storage locations in
            // this engine; v2.34: the name IS validated against
            // the registry, as PG does.
            if !tablespace_exists(&eng.db, tablespace) {
                return Err(exec_err(
                    "42704",
                    format!("tablespace \"{}\" does not exist", tablespace),
                ));
            }
        }
        AlterIndexAction::AttachPartition { child } => {
            let child_found = eng.db.find_index(child, ctx.snap, &ctx.all_xids).is_some()
                || eng
                    .db
                    .temp_indexes
                    .get(&ctx.session)
                    .is_some_and(|m| m.contains_key(child));
            if !child_found {
                return Err(exec_err(
                    "42P01",
                    format!("relation \"{}\" does not exist", child),
                ));
            }
            // v2.16: PG19 AttachPartitionIndex — when the parent
            // index backs a constraint, the child index must back
            // a corresponding constraint on its own table (55000).
            {
                let constraint_backed = |tbl: &str, idx: &str| {
                    eng.db
                        .find_table(tbl, ctx.snap, &ctx.all_xids, ctx.session)
                        .is_some_and(|t| {
                            t.pkey.as_ref().is_some_and(|p| p.name == idx)
                                || t.uniques.iter().any(|u| u.name == idx)
                                || t.excls.iter().any(|x| x.name == idx)
                        })
                };
                let child_tbl = eng
                    .db
                    .find_index(child, ctx.snap, &ctx.all_xids)
                    .map(|ci| ci.def.table.clone());
                if constraint_backed(&ix.def.table, name)
                    && child_tbl
                        .as_ref()
                        .is_some_and(|ct| !constraint_backed(ct, child))
                {
                    return Err(exec_err(
                        "55000",
                        format!(
                            "cannot attach index \"{}\" as a partition of index \"{}\"",
                            child, name
                        ),
                    ));
                }
            }
            // v2.29: real linkage. The child must be an index on a
            // partition of the parent index's table, with a matching
            // definition (PG19 AttachPartitionIndex / CompareIndexDefs);
            // success records the pg_inherits link. Already-attached
            // to this same parent is a quiet no-op.
            {
                let child_ix = eng
                    .db
                    .find_index(child, ctx.snap, &ctx.all_xids)
                    .cloned()
                    .or_else(|| {
                        eng.db
                            .temp_indexes
                            .get(&ctx.session)
                            .and_then(|m| m.get(child))
                            .cloned()
                    });
                if let Some(cix) = child_ix {
                    if cix.def.parent_index.as_deref() == Some(name) {
                        // Already attached here: quiet.
                    } else {
                        let parent_tbl = ix.def.table.clone();
                        let child_tbl = cix.def.table.clone();
                        let on_partition = eng
                            .db
                            .find_table(&child_tbl, ctx.snap, &ctx.all_xids, ctx.session)
                            .is_some_and(|t| {
                                t.partition.as_ref().and_then(|p| p.parent.as_deref())
                                    == Some(parent_tbl.as_str())
                            });
                        let fail = |detail: String| ExecError {
                            code: "55000",
                            message: format!(
                                "cannot attach index \"{}\" as a partition of index \"{}\"",
                                child, name
                            ),
                            detail: Some(detail),
                            hint: None,
                        };
                        if !on_partition {
                            return Err(fail(format!(
                                "Index \"{}\" is not an index on any partition of table \"{}\"",
                                child, parent_tbl
                            )));
                        }
                        if cix.def.parent_index.is_some() {
                            return Err(fail(format!(
                                "Another index \"{}\" is already attached for partition \"{}\"",
                                cix.def.parent_index.clone().unwrap_or_default(),
                                child_tbl
                            )));
                        }
                        // A sibling already attached for this partition?
                        let sibling = eng
                            .db
                            .visible_indexes_for(&child_tbl, ctx.snap, &ctx.all_xids, ctx.session)
                            .into_iter()
                            .find(|s| {
                                s.def.parent_index.as_deref() == Some(name) && s.def.name != *child
                            })
                            .map(|s| s.def.name.clone());
                        if let Some(sib) = sibling {
                            return Err(fail(format!(
                                "Another index \"{}\" is already attached for partition \"{}\"",
                                sib, child_tbl
                            )));
                        }
                        if !index_defs_equivalent(&cix.def, &ix.def) {
                            return Err(fail("The index definitions do not match.".to_string()));
                        }
                        relink_index_parent(eng, ctx, child, Some(name.to_string()))?;
                    }
                }
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "ALTER INDEX".to_string(),
    })
}

pub(crate) fn exec_drop_index(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    names: &[String],
    if_exists: bool,
    // v2.29: DROP INDEX CONCURRENTLY.
    concurrently: bool,
) -> Result<ExecResult, ExecError> {
    // v0.89: like PostgreSQL, resolve every name before dropping any: a
    // missing name anywhere in the list aborts the whole statement with
    // 42P01 and no index is dropped (the old sequential loop left
    // earlier names dropped when a later name was missing).
    for name in names {
        let temp_hit = eng
            .db
            .temp_indexes
            .get(&ctx.session)
            .and_then(|m| m.get(name))
            .filter(|ix| index_visible(&ix.def, ctx.snap, &ctx.all_xids))
            .cloned();
        let perm_hit = eng.db.find_index(name, ctx.snap, &ctx.all_xids).cloned();
        let found = temp_hit.clone().or_else(|| perm_hit.clone());
        if found.is_none() && !if_exists {
            return Err(exec_err(
                "42P01",
                format!("index \"{}\" does not exist", name),
            ));
        }
        // v2.49: an index backing a PRIMARY KEY / UNIQUE constraint
        // (the USING INDEX linkage: constraint and index share the
        // name in this engine) cannot be dropped directly — PG19
        // reports the dependency (2BP01) with a drop-the-constraint
        // hint (create_index cwi_test: DROP INDEX cwi_replaced_pkey).
        if let Some(f) = &found {
            let tbl = eng
                .db
                .find_table(&f.def.table, ctx.snap, &ctx.all_xids, ctx.session)
                .cloned();
            if let Some(t) = tbl {
                let backs = t.pkey.as_ref().is_some_and(|p| p.name == *name)
                    || t.uniques.iter().any(|u| u.name == *name);
                if backs {
                    let mut e = exec_err(
                        "2BP01",
                        format!(
                            "cannot drop index {} because constraint {} on table {} requires it",
                            name, name, f.def.table
                        ),
                    );
                    e.hint = Some(format!(
                        "You can drop constraint {} on table {} instead.",
                        name, f.def.table
                    ));
                    return Err(e);
                }
            }
        }
        // v2.29: a physical child index cannot be dropped directly
        // (PG19 dependency check, 2BP01); drop its parent instead.
        if let Some(f) = &found {
            if let Some(parent) = &f.def.parent_index {
                return Err(exec_err(
                    "2BP01",
                    format!(
                        "cannot drop index {} because index {} requires it",
                        name, parent
                    ),
                ));
            }
            // v2.29: DROP INDEX CONCURRENTLY on a partitioned index
            // is rejected (tablecmds.c) — except for TEMP partitioned
            // indexes, where PG performs the drop (indexing.sql).
            if concurrently && temp_hit.is_none() {
                let partitioned = eng
                    .db
                    .find_table(&f.def.table, ctx.snap, &ctx.all_xids, ctx.session)
                    .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.is_partitioned));
                if partitioned {
                    return Err(exec_err(
                        "0A000",
                        format!("cannot drop partitioned index \"{}\" concurrently", name),
                    ));
                }
            }
        }
    }
    for name in names {
        // v2.29: dropping a partitioned index drops its whole
        // descendant family with it (children first).
        let family = index_family_names(eng, ctx, name);
        for member in family.iter().skip(1).rev() {
            exec_drop_one_index(eng, ctx, member, true)?;
        }
        exec_drop_one_index(eng, ctx, name, if_exists)?;
        // v2.34: pg_stat — the index's stats entry follows the
        // table-drop lifecycle (pgstat.rs note_drop_rel).
        let key = if eng
            .db
            .temp_indexes
            .get(&ctx.session)
            .map(|m| m.contains_key(name))
            .unwrap_or(false)
        {
            pgstat_temp_key(ctx.session, name)
        } else {
            name.clone()
        };
        note_drop_rel(eng, ctx.session, ctx.own, &key);
    }
    Ok(ExecResult::Command {
        tag: "DROP INDEX".to_string(),
    })
}

pub(crate) fn exec_drop_one_index(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_exists: bool,
) -> Result<(), ExecError> {
    // v0.87: check session-local temp indexes first.
    let temp_snapshot = eng
        .db
        .temp_indexes
        .get(&ctx.session)
        .and_then(|m| m.get(name))
        .filter(|ix| index_visible(&ix.def, ctx.snap, &ctx.all_xids))
        .cloned();
    if let Some(snapshot) = temp_snapshot {
        // v0.11: dropping an index needs its table's owner (or a superuser).
        require_table_owner(eng, ctx, &snapshot.def.table.clone())?;
        if let Some(m) = eng.db.temp_indexes.get_mut(&ctx.session) {
            if let Some(ix) = m.get_mut(name) {
                ix.def.dropped_xmax = ctx.own;
            }
        }
        ctx.writes.push(WriteOp::DropTempIndex {
            session: ctx.session,
            name: name.to_string(),
            index: snapshot,
        });
        return Ok(());
    }
    // Snapshot the definition first: the write log's undo restores it on
    // ROLLBACK, and the WAL replays the drop on commit.
    // v0.11: dropping an index needs its table's owner (or a superuser).
    if let Some(ix) = eng.db.find_index(name, ctx.snap, &ctx.all_xids) {
        require_table_owner(eng, ctx, &ix.def.table.clone())?;
    }
    let snapshot = match eng.db.find_index(name, ctx.snap, &ctx.all_xids) {
        Some(ix) => ix.clone(),
        None => {
            if if_exists {
                return Ok(());
            }
            return Err(exec_err(
                "42P01",
                format!("index \"{}\" does not exist", name),
            ));
        }
    };
    eng.db
        .find_index_mut(name, ctx.snap, &ctx.all_xids)
        .expect("index still present; engine lock held throughout")
        .def
        .dropped_xmax = ctx.own;
    // v2.55: the write op names the storage key (WAL replay and
    // undo address the map by key).
    let key = eng
        .db
        .index_storage_key(&snapshot.def.table, &snapshot.def.name);
    ctx.writes.push(WriteOp::DropIndex {
        name: key,
        index: snapshot,
    });
    Ok(())
}

// --- v0.8 planner ----------------------------------------------------------

/// One usable index bound extracted from a WHERE conjunct.
#[derive(Clone)]
pub(crate) enum IndexBoundKind {
    Eq,
    /// Greater-than; bool = inclusive.
    Gt(bool),
    /// Less-than; bool = inclusive.
    Lt(bool),
}

/// Try to read one WHERE conjunct as bounds on this table's columns.
/// `None` when the conjunct is not indexable — never an error, the
/// residual filter handles it.
pub(crate) fn conjunct_bounds(
    e: &Expr,
    qual: &str,
    table_name: &str,
    columns: &[(String, ColType)],
) -> Option<Vec<(usize, IndexBoundKind, Value)>> {
    // Resolve `Column op Literal` in either order, normalizing the
    // comparison direction.
    let from_cmp =
        |op: &CmpOp, left: &Expr, right: &Expr| -> Option<(usize, IndexBoundKind, Value)> {
            let (col_side, lit_side, flip) = match (left, right) {
                (Expr::Column { .. }, Expr::Literal(_)) => (left, right, false),
                (Expr::Literal(_), Expr::Column { .. }) => (right, left, true),
                _ => return None,
            };
            let (cq, cname) = match col_side {
                Expr::Column { table, name } => (table, name),
                _ => return None,
            };
            if let Some(cq) = cq {
                if cq != qual && cq != table_name {
                    return None;
                }
            }
            let lit = match lit_side {
                Expr::Literal(l) => l,
                _ => return None,
            };
            let pos = columns.iter().position(|(n, _)| n == cname)?;
            let (_, ctype) = &columns[pos];
            // The literal is coerced to the column type, exactly like an
            // INSERT value; anything uncoercible stays a sequential scan.
            let v = coerce_literal(lit, ctype, cname).ok()?;
            let kind = match (op, flip) {
                (CmpOp::Eq, _) => IndexBoundKind::Eq,
                (CmpOp::Gt, false) | (CmpOp::Lt, true) => IndexBoundKind::Gt(false),
                (CmpOp::Ge, false) | (CmpOp::Le, true) => IndexBoundKind::Gt(true),
                (CmpOp::Lt, false) | (CmpOp::Gt, true) => IndexBoundKind::Lt(false),
                (CmpOp::Le, false) | (CmpOp::Ge, true) => IndexBoundKind::Lt(true),
                _ => return None, // <> is never indexable
            };
            Some((pos, kind, v))
        };
    match e {
        Expr::Cmp { op, left, right } => from_cmp(op, left, right).map(|b| vec![b]),
        Expr::Between {
            expr,
            low,
            high,
            neg,
        } => {
            if *neg {
                return None;
            }
            let (cq, cname) = match &**expr {
                Expr::Column { table, name } => (table, name),
                _ => return None,
            };
            if let Some(cq) = cq {
                if cq != qual && cq != table_name {
                    return None;
                }
            }
            let lo = match &**low {
                Expr::Literal(l) => l,
                _ => return None,
            };
            let hi = match &**high {
                Expr::Literal(l) => l,
                _ => return None,
            };
            let pos = columns.iter().position(|(n, _)| n == cname)?;
            let (_, ctype) = &columns[pos];
            let lo_v = coerce_literal(lo, ctype, cname).ok()?;
            let hi_v = coerce_literal(hi, ctype, cname).ok()?;
            Some(vec![
                (pos, IndexBoundKind::Gt(true), lo_v),
                (pos, IndexBoundKind::Lt(true), hi_v),
            ])
        }
        _ => None,
    }
}

/// v1.62: estimated heap page count for the scan-type choice — PG19's
/// own heap-page accounting (`pg_heap_page_count`, the v1.41 port of
/// hio.c placement) over every row version in the table. PG's planner
/// costs `baserel->pages` (the physical page count, dead tuples
/// included — rustgres has no VACUUM), so this deliberately ignores
/// snapshot visibility, mirroring `relpages`.
pub(crate) fn est_heap_pages(t: &Table) -> u64 {
    // A page holds at most 291 minimum-size tuples
    // (`MAX_HEAP_TUPLES_PER_PAGE` inside `pg_heap_page_count`); past
    // that the table provably exceeds one page without measuring
    // every tuple. Checked against `t.rows.len()` up front (not
    // discovered 291 `pg_heap_tuple_len` calls into the loop below):
    // the result past the cap is the constant `2` regardless of what
    // those lengths are, so computing them first and discarding them
    // was pure waste for every table at or above the cap.
    const MAX_TUPLES_PER_PAGE: usize = 291;
    if t.rows.len() >= MAX_TUPLES_PER_PAGE {
        return 2;
    }
    let lens: Vec<usize> = t.rows.iter().map(|rv| pg_heap_tuple_len(t, rv)).collect();
    // `pg_heap_page_count` returns bytes; one heap page is 8192.
    pg_heap_page_count(t, &lens) / 8192
}

/// Planned access path for one base-table scan.
#[derive(Clone, Debug)]
pub(crate) enum AccessPath {
    SeqScan,
    IndexScan {
        index: String,
        /// Equality values for the leading index columns.
        prefix: Vec<Value>,
        /// Optional range on the next index column: (value, inclusive).
        lo: Option<(Value, bool)>,
        hi: Option<(Value, bool)>,
        /// Human-readable condition for EXPLAIN.
        cond: String,
        /// v1.08: AND-conjunct indices consumed by `cond` (the rest stay
        /// residual Filters).
        used: Vec<usize>,
    },
}

/// Choose an access path for one base-table source. The index scan's row
/// set is always a *superset* of the true matches (same-type bounds under
/// the index's own ordering); the executor still applies the full residual
/// predicate and MVCC visibility, so a wrong choice costs speed, never
/// correctness.
pub(crate) fn plan_access_path(
    db: &Database,
    t: &Table,
    table_name: &str,
    qual: &str,
    where_: Option<&Expr>,
    snap: &Snapshot,
    own: u64,
    session: u64,
) -> AccessPath {
    let w = match where_ {
        Some(w) => w,
        None => return AccessPath::SeqScan,
    };
    // Gather per-column bounds from the AND-conjuncts, remembering which
    // conjunct each bound came from (v1.08: the winner's used set becomes
    // the Index Cond; the rest stay residual Filters).
    let mut col_bounds: HashMap<usize, Vec<(IndexBoundKind, Value, usize)>> = HashMap::new();
    for (ci, c) in split_conjuncts(w).iter().enumerate() {
        if let Some(bs) = conjunct_bounds(c, qual, table_name, &t.columns) {
            for (pos, kind, v) in bs {
                col_bounds.entry(pos).or_default().push((kind, v, ci));
            }
        }
    }
    if col_bounds.is_empty() {
        return AccessPath::SeqScan;
    }
    // Prefer the longest equality prefix; a point lookup beats a range,
    // and more bound columns beat fewer.
    let mut best: Option<AccessPath> = None;
    let mut best_score = (0usize, 0usize, false);
    for ix in db.visible_indexes_for(table_name, snap, &[own], session) {
        // v0.88: expression / partial indexes are catalog-only (never
        // built); no scan path may consult them.
        if !ix.def.planner_usable {
            continue;
        }
        // v2.50: index keys order values lexically (index_key_cmp),
        // but enum columns order by label position — an index range
        // scan over an enum key would return the wrong row set, so
        // enum-keyed indexes are catalog-only for planning (the seq
        // scan re-applies the full predicate with enum semantics).
        if ix
            .def
            .cols
            .iter()
            .any(|&cp| t.enum_types.get(cp).is_some_and(|e| e.is_some()))
        {
            continue;
        }
        let mut prefix: Vec<Value> = Vec::new();
        // v1.08: (conjunct index, text); sorted by source order for PG.
        let mut cond_parts: Vec<(usize, String)> = Vec::new();
        // v1.08: conjunct indices consumed by this candidate's cond.
        let mut used: Vec<usize> = Vec::new();
        // v1.08: render one bound like PG19's indexqual deparse
        // `(col op const)`. Values with no faithful PG spelling fall back
        // to the legacy bare text (wrong, EXPECTED-FAIL via mask) — the
        // access path itself (prefix/lo/hi) is never affected by display.
        let bound_text = |col_name: &str, pos: usize, op: &str, v: &Value| -> String {
            let (_, ctype) = &t.columns[pos];
            match pg_value_text(v, *ctype) {
                Some(val) => format!("({col_name} {op} {val})"),
                None => format!("({col_name} {op} {})", value_to_text_cast(v)),
            }
        };
        let mut i = 0;
        while i < ix.def.cols.len() {
            let cp = ix.def.cols[i];
            let eq_val = col_bounds
                .get(&cp)
                .and_then(|bs| bs.iter().find(|(k, _, _)| matches!(k, IndexBoundKind::Eq)));
            match eq_val {
                Some((_, v, ci)) => {
                    let t = bound_text(&ix.def.col_names[i], cp, "=", v);
                    cond_parts.push((*ci, t));
                    used.push(*ci);
                    prefix.push(v.clone());
                    i += 1;
                }
                None => break,
            }
        }
        // Optional range on the next column — or on the leading column
        // when there is no equality prefix at all. When several bounds
        // exist for one side the first wins — a wider range is still a
        // correct superset.
        let (mut lo, mut hi): (Option<(Value, bool)>, Option<(Value, bool)>) = (None, None);
        if i < ix.def.cols.len() {
            if let Some(bs) = col_bounds.get(&ix.def.cols[i]) {
                for (k, v, ci) in bs {
                    match k {
                        IndexBoundKind::Gt(incl) if lo.is_none() => {
                            let op = if *incl { ">=" } else { ">" };
                            let t = bound_text(&ix.def.col_names[i], ix.def.cols[i], op, v);
                            cond_parts.push((*ci, t));
                            used.push(*ci);
                            lo = Some((v.clone(), *incl));
                        }
                        IndexBoundKind::Lt(incl) if hi.is_none() => {
                            let op = if *incl { "<=" } else { "<" };
                            let t = bound_text(&ix.def.col_names[i], ix.def.cols[i], op, v);
                            cond_parts.push((*ci, t));
                            used.push(*ci);
                            hi = Some((v.clone(), *incl));
                        }
                        _ => {}
                    }
                }
            }
        }
        if i == 0 && lo.is_none() && hi.is_none() {
            continue; // leading column unbound: index not usable
        }
        let is_point = i == ix.def.cols.len() && lo.is_none() && hi.is_none();
        let bound_cols = i + usize::from(lo.is_some() || hi.is_some());
        let score = (i, bound_cols, is_point);
        if score > best_score {
            best_score = score;
            used.sort_unstable();
            used.dedup();
            best = Some(AccessPath::IndexScan {
                index: ix.def.name.clone(),
                prefix,
                lo,
                hi,
                // PG parenthesizes each index qual; a multi-qual cond
                // wraps the AND list in one more pair, in source order.
                cond: {
                    // v1.08: `split_conjuncts` returns reversed source order,
                    // so sort `ci` descending to restore source order.
                    cond_parts.sort_by_key(|(ci, _)| std::cmp::Reverse(*ci));
                    let texts: Vec<&str> = cond_parts.iter().map(|(_, t)| t.as_str()).collect();
                    if texts.len() == 1 {
                        texts[0].to_string()
                    } else {
                        format!("({})", texts.join(" AND "))
                    }
                },
                used,
            });
        }
    }
    // v1.62: PG19 cost-model parity for tiny tables. PG19's `cost_index`
    // (costsize.c) can never beat `cost_seqscan` on a single-page
    // relation: the index path's I/O floor is one `random_page_cost`
    // (4x `seq_page_cost`) plus the index descent, while the seq scan
    // reads the one page at `seq_page_cost` — and `index_pages_fetched`
    // returns >= 1 for any positive fetch count on a 1-page table, so
    // the inequality holds for every selectivity and correlation.
    // PG therefore always Seq-Scans 1-page relations even when a usable
    // index exists (e.g. join.out's `sj`, 4 rows on 1 page). The scan
    // choice never changes results — both scans return the same rows
    // and the full predicate is always re-applied — only the plan.
    // v2.34: the enable_*scan GUCs override the cost choice, like
    // PG's disable-cost mechanism: enable_seqscan=off makes even a
    // 1-page index path win; enable_indexscan=off together with
    // enable_bitmapscan=off forbids the index path entirely (this
    // engine has no separate bitmap path — the index path stands in
    // for it when only bitmap scans are enabled).
    let guc_off = |name: &str| {
        crate::exec::installed_guc(name)
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "off" | "false" | "no" | "0"
                )
            })
            .unwrap_or(false)
    };
    let seq_off = guc_off("enable_seqscan");
    let idx_off = guc_off("enable_indexscan");
    let bmp_off = guc_off("enable_bitmapscan");
    match best {
        Some(AccessPath::IndexScan { .. }) if idx_off && bmp_off => AccessPath::SeqScan,
        Some(AccessPath::IndexScan { .. }) if est_heap_pages(t) <= 1 && !seq_off => {
            AccessPath::SeqScan
        }
        Some(path) => path,
        None => AccessPath::SeqScan,
    }
}

/// Row-version ids from `ix` matching an equality `prefix` plus an
/// optional range on the next key component, in ascending key order.
///
/// The scan starts at the short prefix key: every key with this prefix
/// sorts after it and before any key with a greater prefix (lexicographic
/// order), so the matching keys form the contiguous run up to the first
/// prefix break. Within the run the range component is monotonic, so the
/// high bound stops the scan and the low bound only skips the head.
pub(crate) fn index_scan_ids(
    ix: &Index,
    prefix: &[Value],
    lo: Option<(&Value, bool)>,
    hi: Option<(&Value, bool)>,
) -> Vec<u64> {
    let start = IndexKey(
        prefix
            .iter()
            .cloned()
            .chain(lo.map(|(v, _)| (*v).clone()))
            .collect(),
    );
    let mut out = Vec::new();
    let p = prefix.len();
    let has_range = lo.is_some() || hi.is_some();
    for (k, ids) in ix.tree.range((Bound::Included(&start), Bound::Unbounded)) {
        if k.0.len() < p
            || k.0
                .iter()
                .zip(prefix.iter())
                // Prefix equality in *index* ordering (Numeric 5 = 5.0).
                .any(|(a, b)| index_key_cmp(a, b) != Ordering::Equal)
        {
            break;
        }
        if has_range {
            // A range always sits on column p < ncols here (a full-prefix
            // point lookup never takes this path).
            let c = &k.0[p];
            if let Some((lv, incl)) = lo {
                match index_key_cmp(c, lv) {
                    Ordering::Less => continue,
                    Ordering::Equal if !incl => continue,
                    _ => {}
                }
            }
            if let Some((hv, incl)) = hi {
                match index_key_cmp(c, hv) {
                    Ordering::Greater => break,
                    Ordering::Equal if !incl => break,
                    _ => {}
                }
            }
        }
        out.extend(ids.iter().copied());
    }
    // v1.99: a range-driven scan returns rows in heap order, not key
    // order. PG19 has no plain index scan for mid-size ranges: it
    // uses a Bitmap Heap Scan, whose result order is heap (ctid)
    // order — observable through order-sensitive consumers (window
    // ROWS frames and LIMIT without ORDER BY over an unordered
    // query). A plain index scan in PG is chosen for point lookups
    // (full equality prefix, kept in key order above) and for
    // order-providing scans (a separate path here, `index_order_rows`,
    // which never reaches this function with a filter). Row-version
    // ids increase in insertion order, so sorting them reproduces
    // heap order for the append-mostly tables this affects. This
    // became observable when CREATE INDEX learned to accept
    // opclass suffixes (v1.99): tenk1's indexes now exist during the
    // window suite, exactly as in PG.
    if has_range {
        out.sort_unstable();
    }
    out
}

/// Hint for an index-ordered scan: `SELECT ... FROM t ORDER BY <index cols>`
/// with no WHERE — rows stream out of the index in ORDER BY order and the
/// sort step is skipped.
#[derive(Clone, Debug)]
pub(crate) struct OrderHint {
    pub(crate) index: String,
    pub(crate) desc: bool,
}

/// ORDER BY term rendering for EXPLAIN.
/// v1.03: format a sort key as PG does (`table.column`). When the
/// expression is an unqualified column and `qual` gives the single
/// source table name, qualify it (PG resolves ORDER BY columns to
/// their table).
pub(crate) fn order_term_text_qualified(t: &OrderTerm, qual: Option<&str>) -> String {
    let e = match &t.expr {
        Expr::Column { table, name } => match table {
            Some(tbl) => format!("{}.{}", tbl, name),
            None => match qual {
                Some(q) => format!("{}.{}", q, name),
                None => name.clone(),
            },
        },
        other => format!("{:?}", other),
    };
    if t.desc { format!("{} DESC", e) } else { e }
}

pub(crate) fn plan_order_scan(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    stmt: &SelectStmt,
) -> Option<OrderHint> {
    // Only the simplest shape: single base table, no filter, no
    // aggregation / DISTINCT / grouping. v0.52: DISTINCT ON bails too —
    // its first-row-per-group filter removes rows, which would break the
    // early-LIMIT truncation below (same reason as plain DISTINCT).
    if stmt.from.len() != 1
        || stmt.where_.is_some()
        || stmt.distinct
        || !stmt.distinct_on.is_empty()
    {
        return None;
    }
    if is_agg_query(stmt) || !stmt.group_by.is_empty() || stmt.having.is_some() {
        return None;
    }
    if stmt.order_by.is_empty() {
        return None;
    }
    let (table_name, qual) = match &stmt.from[0] {
        FromItem::Table { name, alias, .. } => {
            (name.as_str(), alias.clone().unwrap_or_else(|| name.clone()))
        }
        FromItem::Derived { .. }
        | FromItem::Join { .. }
        | FromItem::Values { .. }
        | FromItem::Function { .. } => return None,
    };
    let t = eng.db.find_table(table_name, snap, &[own], session)?;
    // v2.56: a bare table name shared by live tables in more than one
    // schema makes the name-keyed index resolution below ambiguous:
    // visible_indexes_for / find_index resolve in storage-key space
    // and can hand back the OTHER schema's index, whose row ids then
    // order this table's rows wrongly (generated_virtual's gtest1
    // once generated_stored's gtest1 existed: ORDER BY a returned
    // heap order). Falling back to the sort is always correct.
    if !table_name.contains('.') {
        let mut live_with_leaf = 0usize;
        for (k, vs) in &eng.db.tables {
            if k.rsplit('.').next().unwrap_or(k.as_str()) == table_name
                && vs
                    .iter()
                    .any(|v| crate::storage::table_visible(v, snap, &[own]))
            {
                live_with_leaf += 1;
            }
        }
        if live_with_leaf > 1 {
            return None;
        }
    }
    // v2.03: RLS-enabled tables never take the index-order fast path.
    // The scan layer drops the hint for RLS tables (policy quals must
    // filter before any ordering/LIMIT shortcut); if the planner still
    // handed out a hint, run_select would skip the ORDER BY sort while
    // the scan returned heap order — the v2.02-found defect where
    // SELECT ... ORDER BY over an RLS table came back unsorted.
    if t.rls_enabled {
        return None;
    }
    // v2.25: a partitioned parent's rows live in its leaves and its
    // own index tree covers none of them, so the index cannot certify
    // scan order — the scan layer concatenates leaf rows (in leaf
    // order), and trusting the hint returned them unsorted
    // (indexing.sql's final idxpart SELECT). True leaves and plain
    // tables keep the hint: their indexes cover their rows.
    if t.partition
        .as_ref()
        .is_some_and(|p| p.is_partitioned || !p.children.is_empty())
    {
        return None;
    }
    // ORDER BY alias safety: an unqualified ORDER BY column that matches a
    // select-list output name resolves to the *output* value (which may be
    // an expression), not the raw column — unless the select item is the
    // identical expression. Qualified terms always read the column.
    for term in &stmt.order_by {
        if let Expr::Column { table: None, name } = &term.expr {
            for item in &stmt.items {
                match item {
                    SelectItem::Expr { expr: e, alias } => {
                        let out_name = alias.clone().unwrap_or_else(|| expr_col_name(e));
                        if out_name == *name && e != &term.expr {
                            return None;
                        }
                    }
                    SelectItem::All | SelectItem::AllOf(_) | SelectItem::CompositeStar(_) => {}
                }
            }
        }
    }
    // Every term must be a plain column of this table, all in the same
    // direction, with default NULL placement (NULLs sort high in the
    // index: NULLS LAST for ASC, NULLS FIRST for DESC — Postgres'
    // defaults, matching compare_values).
    let desc = stmt.order_by[0].desc;
    let mut cols: Vec<String> = Vec::new();
    for term in &stmt.order_by {
        if term.desc != desc {
            return None;
        }
        if term.nulls_first.unwrap_or(desc) != desc {
            return None;
        }
        match &term.expr {
            Expr::Column { table, name } => {
                if let Some(q) = table {
                    if q != &qual && q != table_name {
                        return None;
                    }
                }
                if !t.columns.iter().any(|(n, _)| n == name) {
                    return None;
                }
                cols.push(name.clone());
            }
            _ => return None,
        }
    }
    // An index whose columns are exactly this sequence (indexes are
    // ascending; a DESC query scans it backwards).
    // An index whose leading columns are exactly this sequence satisfies
    // the ordering (indexes are ascending; a DESC query scans backwards).
    // A composite index also satisfies a prefix: (a,b) order implies
    // a-order.
    // v0.88: only all-ascending, default-null-placement, planner-usable
    // indexes are trusted here. A DESC (or otherwise directed) index is
    // built in canonical ascending order with the direction stored as
    // catalog metadata, so streaming it as if it were ordered would
    // produce wrong row order; those queries fall back to Sort (which is
    // what happened before v0.88 accepted the DDL at all).
    for ix in eng
        .db
        .visible_indexes_for(table_name, snap, &[own], session)
    {
        if !ix.def.planner_usable
            || ix.def.desc.iter().any(|d| *d)
            || ix.def.nulls_first.iter().any(|n| *n)
        {
            continue;
        }
        // v2.50: enum columns order by label position, not by the
        // index's lexical key order — never stream them as ordered.
        if ix
            .def
            .cols
            .iter()
            .any(|&cp| t.enum_types.get(cp).is_some_and(|e| e.is_some()))
        {
            continue;
        }
        if ix.def.col_names.len() >= cols.len() && ix.def.col_names[..cols.len()] == cols[..] {
            return Some(OrderHint {
                index: ix.def.name.clone(),
                desc,
            });
        }
    }
    None
}

/// Rows of one base table in index key order (for ORDER BY ... LIMIT with
/// no WHERE). NULL placement matches the ORDER BY defaults: ascending
/// scans yield NULLS LAST, descending scans NULLS FIRST. Stops after
/// `limit` *visible* rows when set — the caller guarantees no residual
/// filter, DISTINCT, or aggregation can remove rows afterwards.
pub(crate) fn index_order_rows(
    ix: &Index,
    t: &Table,
    table_name: &str,
    // v1.17: range qualifier (alias) for RowProv, so `a.xmin` resolves.
    qual: &str,
    desc: bool,
    snap: &Snapshot,
    own: u64,
    need_prov: bool,
    limit: Option<usize>,
) -> Vec<QRow> {
    let mut rows = Vec::new();
    // Walk the buckets in index order, resolving each id to its visible
    // heap version, and stop as soon as `limit` visible rows exist.
    let mut iter: Box<dyn Iterator<Item = (&IndexKey, &Vec<u64>)>> = if desc {
        Box::new(ix.tree.iter().rev())
    } else {
        Box::new(ix.tree.iter())
    };
    'scan: for (_, ids) in iter.by_ref() {
        for &id in ids {
            if let Some(n) = limit {
                if rows.len() >= n {
                    break 'scan;
                }
            }
            if let Some(pos) = t.row_pos(id) {
                let r = &t.rows[pos];
                if row_visible(r, snap, &[own]) {
                    rows.push(QRow {
                        cells: r.values.clone(),
                        prov: if need_prov {
                            vec![RowProv {
                                qual: qual.to_string(),
                                table: table_name.to_string(),
                                row_id: r.id,
                            }]
                        } else {
                            Vec::new()
                        },
                    });
                }
            }
        }
    }
    rows
}
