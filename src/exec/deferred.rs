// v2.06: deferred foreign-key checking (PG19 trigger.c's
// after-trigger queue, simplified to a per-session queue in the
// Engine). A DEFERRABLE FK whose current mode is deferred (INITIALLY
// DEFERRED, or SET CONSTRAINTS ... DEFERRED) queues its checks
// instead of running them at the DML statement; the queue fires at
// COMMIT, at the end of an autocommit statement, and on
// SET CONSTRAINTS ... IMMEDIATE.
//
// Fire-time semantics mirror PG's trigger re-execution: the row is
// judged by its CURRENT image. Child entries re-validate by key
// (any visible child row still carrying the queued key must find it
// in the parent). Parent entries carry the referenced row's
// pre-change image; if the key is back in the parent, nothing
// happens, otherwise the referential action is planned then, with
// the parent row's current image as the update target.
use super::*;
use crate::storage::{DeferredFkState, PendingFk, PendingTrig};

/// The session's deferred state, cloned out (queue operations never
/// hold the RefCell borrow across a recursive call).
fn state_of(eng: &Engine, session: u64) -> DeferredFkState {
    eng.deferred_fk
        .borrow()
        .get(&session)
        .cloned()
        .unwrap_or_default()
}

fn store_state(eng: &Engine, session: u64, st: DeferredFkState) {
    if st.queue.is_empty() && st.modes.is_empty() && st.trig_queue.is_empty() {
        eng.deferred_fk.borrow_mut().remove(&session);
    } else {
        eng.deferred_fk.borrow_mut().insert(session, st);
    }
}

/// v2.55: canonical storage form of a table name for deferred
/// bookkeeping. SET CONSTRAINTS records modes under storage keys
/// (all_constraints iterates the tables map), while DML callers
/// pass names as written in the statement — under a non-default
/// search_path the two forms differ and every lookup missed
/// (fkpart9's DEFERRED inserts checked immediately).
fn canon(eng: &Engine, name: &str) -> String {
    eng.db.table_storage_key(name)
}

/// Is this FK currently checked deferred for the session? A
/// non-deferrable or NOT ENFORCED FK is never deferred; an FK being
/// fired right now is forced immediate (its own cascade planning
/// must not re-queue itself).
pub(crate) fn fk_mode_deferred(eng: &Engine, session: u64, child: &str, fk: &FkDef) -> bool {
    if !fk.deferrable || !fk.enforced {
        return false;
    }
    let child = canon(eng, child);
    let st = eng.deferred_fk.borrow();
    let Some(st) = st.get(&session) else {
        return fk.initially_deferred;
    };
    if st.firing.contains(&(child.clone(), fk.name.clone())) {
        return false;
    }
    st.modes
        .get(&(child, fk.name.clone()))
        .copied()
        .unwrap_or(fk.initially_deferred)
}

pub(crate) fn queue_child_fk(
    eng: &Engine,
    session: u64,
    child: &str,
    fk_name: &str,
    key: Vec<Value>,
) {
    let mut map = eng.deferred_fk.borrow_mut();
    map.entry(session)
        .or_default()
        .queue
        .push(PendingFk::Child {
            child: canon(eng, child),
            fk_name: fk_name.to_string(),
            key,
        });
}

/// v2.07: the UNIQUE/PK definition named `con_name` on table `t`.
pub(crate) fn unique_def_of(t: &Table, con_name: &str) -> Option<UniqueDef> {
    if let Some(pk) = &t.pkey {
        if pk.name == con_name {
            return Some(pk.clone());
        }
    }
    t.uniques.iter().find(|u| u.name == con_name).cloned()
}

/// v2.70 (D1): the copy of unique/PK def `u` carried by an ancestor
/// table `t`, matched by SHAPE (kind + key columns) — since v2.70 a
/// partition child's copy of an auto-named constraint is re-chosen
/// from the child table (pu_1_i_key vs the root's pu_i_key), so
/// name-based matching across a partition link no longer works.
/// Mirrors locality::ConRef's shape matching for UNIQUE/PK.
pub(crate) fn unique_def_shape_match(t: &Table, u: &UniqueDef, is_pk: bool) -> Option<UniqueDef> {
    if is_pk {
        t.pkey.as_ref().filter(|pk| pk.cols == u.cols).cloned()
    } else {
        t.uniques.iter().find(|x| x.cols == u.cols).cloned()
    }
}

/// v2.07: the topmost partition ancestor of `table` that carries the
/// unique/PK constraint `con_name` (the table itself when it is not a
/// partition child, or when an ancestor does not carry the name).
/// Deferred revalidation is queued against — and scans from — this
/// root, mirroring PG's partitioned unique index spanning the tree.
/// v2.70 (D1): the root walk formerly in `unique_constraint_root`,
/// extended to also return the
/// constraint's name AT the root — a partition child's copy may be
/// re-chosen from the child table, so the queued revalidation must
/// carry the root's own name for `fire_unique` to resolve it there.
pub(crate) fn unique_constraint_root_named(
    eng: &Engine,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
    table: &str,
    con_name: &str,
) -> (String, String) {
    let mut cur = table.to_string();
    let mut cur_name = con_name.to_string();
    loop {
        let Some(t) = eng.db.find_table(&cur, snap, owns, session) else {
            return (cur, cur_name);
        };
        let Some(parent) = t.partition.as_ref().and_then(|p| p.parent.clone()) else {
            return (cur, cur_name);
        };
        let Some(pt) = eng.db.find_table(&parent, snap, owns, session) else {
            return (cur, cur_name);
        };
        // The current level's def (by name) shape-matches the
        // parent's copy; the parent's name becomes the tracked name.
        let Some(cdef) = unique_def_of(&t, &cur_name) else {
            return (cur, cur_name);
        };
        let is_pk = t.pkey.as_ref().is_some_and(|pk| pk.name == cur_name);
        let Some(pdef) = unique_def_shape_match(pt, &cdef, is_pk) else {
            return (cur, cur_name);
        };
        cur_name = pdef.name.clone();
        cur = parent;
    }
}

/// v2.07: is this UNIQUE/PK currently checked deferred for the
/// session? Mirrors fk_mode_deferred; the SET CONSTRAINTS mode lookup
/// also walks partition ancestors, because the mode is recorded
/// against the table the user named (usually the root) while DML
/// lands on leaves.
pub(crate) fn unique_mode_deferred(
    eng: &Engine,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
    table: &str,
    u: &UniqueDef,
) -> bool {
    if !u.deferrable {
        return false;
    }
    let st = eng.deferred_fk.borrow();
    let Some(st) = st.get(&session) else {
        return u.initially_deferred;
    };
    if st.firing.contains(&(table.to_string(), u.name.clone())) {
        return false;
    }
    // Mode overrides: this table first, then each partition ancestor.
    // v2.70 (D1): the tracked def is re-resolved by shape at each
    // ancestor — its name may have been re-chosen from the child
    // table (pu_1_i_key), while SET CONSTRAINTS recorded the mode
    // under the name the user named on the ancestor (pu_i_key).
    let mut cur = canon(eng, table);
    let mut cur_u = u.clone();
    loop {
        if let Some(m) = st.modes.get(&(cur.clone(), cur_u.name.clone())) {
            return *m;
        }
        let step = eng.db.find_table(&cur, snap, owns, session).and_then(|t| {
            let parent = t.partition.as_ref().and_then(|p| p.parent.clone())?;
            let pt = eng.db.find_table(&parent, snap, owns, session)?;
            let is_pk = t.pkey.as_ref().is_some_and(|pk| pk.name == cur_u.name);
            let pdef = unique_def_shape_match(pt, &cur_u, is_pk)?;
            Some((parent, pdef))
        });
        match step {
            Some((p, pdef)) => {
                cur = p;
                cur_u = pdef;
            }
            None => return u.initially_deferred,
        }
    }
}

/// v2.44: is this EXCLUDE constraint currently checked deferred
/// for the session? The unique_mode_deferred logic parameterized
/// by (name, deferrable, initially_deferred) — exclusion
/// constraints are never inherited, so the ancestor walk only
/// matters for partitioned tables (where the constraint lives on
/// the root and DML lands on leaves).
pub(crate) fn constraint_deferred_now(
    eng: &Engine,
    ctx: &StmtCtx,
    table: &str,
    con_name: &str,
    deferrable: bool,
    initially_deferred: bool,
) -> bool {
    if !deferrable {
        return false;
    }
    let st = eng.deferred_fk.borrow();
    let Some(st) = st.get(&ctx.session) else {
        return initially_deferred;
    };
    if st
        .firing
        .contains(&(table.to_string(), con_name.to_string()))
    {
        return false;
    }
    let mut cur = canon(eng, table);
    loop {
        if let Some(m) = st.modes.get(&(cur.clone(), con_name.to_string())) {
            return *m;
        }
        let parent = eng
            .db
            .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
            .and_then(|t| t.partition.as_ref().and_then(|p| p.parent.clone()));
        match parent {
            Some(p) => cur = p,
            None => return initially_deferred,
        }
    }
}

/// v2.44: queue a deferred EXCLUDE revalidation (deduplicated like
/// queue_unique; firing rescans the table pairwise).
pub(crate) fn queue_excl(eng: &Engine, session: u64, table: &str, con_name: &str) {
    let mut map = eng.deferred_fk.borrow_mut();
    let st = map.entry(session).or_default();
    let table = &canon(eng, table);
    let exists = st.queue.iter().any(|e| {
        matches!(e, PendingFk::Excl { table: t2, con_name: c }
            if t2 == table && c == con_name)
    });
    if !exists {
        st.queue.push(PendingFk::Excl {
            table: table.to_string(),
            con_name: con_name.to_string(),
        });
    }
}

/// v2.44: fire one queued deferred EXCLUDE revalidation.
fn fire_excl(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    con_name: &str,
) -> Result<(), ExecError> {
    crate::exec::indexes::check_exclusion_table_rescan(eng, ctx, table, con_name)
}

/// v2.07: queue a deferred UNIQUE/PK revalidation (deduplicated: one
/// entry per (root, constraint) is enough — firing rescans the tree).
pub(crate) fn queue_unique(eng: &Engine, session: u64, root: &str, con_name: &str) {
    let root = &canon(eng, root);
    let mut map = eng.deferred_fk.borrow_mut();
    let st = map.entry(session).or_default();
    let exists = st.queue.iter().any(|e| {
        matches!(e, PendingFk::Unique { table, con_name: c }
            if table == root && c == con_name)
    });
    if !exists {
        st.queue.push(PendingFk::Unique {
            table: root.to_string(),
            con_name: con_name.to_string(),
        });
    }
}

/// v2.07: verdict for one violated unique index on `table`.
pub(crate) enum UniqueVerdict {
    /// The backing constraint is currently deferred: the violation
    /// was queued for commit-time revalidation.
    Queued,
    /// Immediate violation; the payload is the name PG names in the
    /// 23505 message (the constraint name, or the index name for a
    /// standalone unique index).
    Immediate(String),
}

/// v2.07: classify one violated unique index name on `table`: map
/// the backing index to its constraint definition and, when that
/// constraint is currently deferred, queue the revalidation.
pub(crate) fn unique_verdict(
    eng: &Engine,
    snap: &Snapshot,
    owns: &[u64],
    session: u64,
    table: &str,
    index_name: &str,
) -> UniqueVerdict {
    let Some(t) = eng.db.find_table(table, snap, owns, session) else {
        return UniqueVerdict::Immediate(index_name.to_string());
    };
    let is_child = t.partition.as_ref().is_some_and(|p| p.parent.is_some());
    let mut all: Vec<&UniqueDef> = t.uniques.iter().collect();
    if let Some(pk) = &t.pkey {
        all.push(pk);
    }
    let u = all.into_iter().find(|u| {
        let is_pk = t.pkey.as_ref().is_some_and(|pk| pk.name == u.name);
        u.name == index_name || constraint_index_name(table, u, is_pk, is_child) == index_name
    });
    match u {
        Some(u) if unique_mode_deferred(eng, snap, owns, session, table, u) => {
            let (root, root_name) =
                unique_constraint_root_named(eng, snap, owns, session, table, &u.name);
            queue_unique(eng, session, &root, &root_name);
            UniqueVerdict::Queued
        }
        Some(u) => UniqueVerdict::Immediate(u.name.clone()),
        None => UniqueVerdict::Immediate(index_name.to_string()),
    }
}

/// v2.07: decide a set of violated unique index names (from
/// unique_violations_all) for one DML row on `table`: violations on
/// currently-deferred constraints are QUEUED for commit-time
/// revalidation; the first violation on an immediate constraint (or
/// on a standalone unique index, which has no constraint to defer)
/// errors 23505 naming the constraint, like PG.
pub(crate) fn resolve_unique_violations(
    eng: &Engine,
    ctx: &StmtCtx,
    table: &str,
    violated: Vec<String>,
) -> Result<(), ExecError> {
    for index_name in violated {
        if let UniqueVerdict::Immediate(name) = unique_verdict(
            eng,
            ctx.snap,
            &ctx.all_xids,
            ctx.session,
            table,
            &index_name,
        ) {
            return Err(unique_violation_err(&name));
        }
    }
    Ok(())
}

/// v2.07: fire one queued deferred UNIQUE/PK revalidation: scan the
/// root table and every partition descendant, group visible rows by
/// the constraint key (IndexKey semantics, so NUMERIC 1 == INT 1),
/// and fail 23505 on any surviving duplicate. NULL keys never
/// conflict unless the constraint is NULLS NOT DISTINCT (v2.08).
/// Rows are remapped to the root's column order by name.
fn fire_unique(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    root: &str,
    con_name: &str,
) -> Result<(), ExecError> {
    let Some(rt) = eng
        .db
        .find_table(root, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(()); // table dropped inside the transaction
    };
    let Some(u) = unique_def_of(&rt, con_name) else {
        return Ok(()); // constraint dropped inside the transaction
    };
    let root_cols: Vec<(String, ColType)> = rt.columns.clone();
    let key_pos: Vec<usize> = u
        .cols
        .iter()
        .map(|c| {
            root_cols
                .iter()
                .position(|(n, _)| n == c)
                .expect("unique columns validated at DDL")
        })
        .collect();
    // Root + all descendants (collect_partition_leaves includes the
    // root itself when it is not partitioned).
    let mut tables = collect_partition_leaves(&eng.db, root, ctx.snap, ctx.own, ctx.session);
    if !tables.iter().any(|t| t == root) {
        tables.push(root.to_string());
    }
    let mut seen: std::collections::BTreeSet<IndexKey> = std::collections::BTreeSet::new();
    for tname in &tables {
        let Some(t) = eng
            .db
            .find_table(tname, ctx.snap, &ctx.all_xids, ctx.session)
            .cloned()
        else {
            continue;
        };
        for r in t
            .rows
            .iter()
            .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        {
            let vals = remap_parent_to_leaf(&t.columns, &root_cols, &r.values);
            let key = temp_key(&key_pos, &vals);
            if !u.nulls_not_distinct && key.0.iter().any(|v| matches!(v, Value::Null)) {
                continue; // NULLs never conflict (NULLS DISTINCT)
            }
            if !seen.insert(key) {
                return Err(unique_violation_err(con_name));
            }
        }
    }
    Ok(())
}

pub(crate) fn queue_parent_fk(
    eng: &Engine,
    session: u64,
    parent: &str,
    child: &str,
    fk_name: &str,
    row_id: u64,
    old_values: Row,
) {
    let mut map = eng.deferred_fk.borrow_mut();
    map.entry(session)
        .or_default()
        .queue
        .push(PendingFk::Parent {
            parent: canon(eng, parent),
            child: canon(eng, child),
            fk_name: fk_name.to_string(),
            row_id,
            old_values,
        });
}

/// Server savepoint support: (queue length, modes, trig queue
/// length) snapshot. v2.09 added the trigger queue length.
pub(crate) fn deferred_mark(
    eng: &Engine,
    session: u64,
) -> (usize, HashMap<(String, String), bool>, usize) {
    let st = state_of(eng, session);
    (st.queue.len(), st.modes, st.trig_queue.len())
}

/// Server savepoint support: truncate the queues and restore modes.
pub(crate) fn deferred_restore(
    eng: &Engine,
    session: u64,
    mark: &(usize, HashMap<(String, String), bool>, usize),
) {
    let mut st = state_of(eng, session);
    st.queue.truncate(mark.0);
    st.modes = mark.1.clone();
    st.trig_queue.truncate(mark.2);
    store_state(eng, session, st);
}

/// v2.09: is this constraint trigger currently deferred for the
/// session? Non-deferrable / non-enforced triggers never defer; a
/// trigger being fired right now is forced immediate.
pub(crate) fn trig_mode_deferred(
    eng: &Engine,
    session: u64,
    table: &str,
    tr: &crate::sql::TriggerDef,
) -> bool {
    if !tr.deferrable || !tr.enforced {
        return false;
    }
    let st = eng.deferred_fk.borrow();
    let Some(st) = st.get(&session) else {
        return tr.initially_deferred;
    };
    let table = &canon(eng, table);
    if st.firing.contains(&(table.clone(), tr.name.clone())) {
        return false;
    }
    st.modes
        .get(&(table.clone(), tr.name.clone()))
        .copied()
        .unwrap_or(tr.initially_deferred)
}

/// v2.09: queue one deferred constraint-trigger firing.
pub(crate) fn queue_trig(
    eng: &Engine,
    session: u64,
    def_table: &str,
    fire_table: &str,
    trigger_name: &str,
    event: u8,
    old_values: Option<Row>,
    new_values: Option<Row>,
) {
    let mut map = eng.deferred_fk.borrow_mut();
    map.entry(session)
        .or_default()
        .trig_queue
        .push(PendingTrig {
            def_table: canon(eng, def_table),
            fire_table: canon(eng, fire_table),
            trigger_name: trigger_name.to_string(),
            event,
            old_values,
            new_values,
        });
}

/// v2.09: fire one queued constraint trigger (flush path). The
/// definition is re-read from the defining table (a trigger dropped
/// inside the transaction simply does not fire, like PG's queue
/// invalidation on DROP); the body runs against the queued images
/// in the firing table's column order.
fn fire_queued_trigger(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    e: &PendingTrig,
) -> Result<(), ExecError> {
    let Some(dt) = eng
        .db
        .find_table(&e.def_table, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(());
    };
    let Some(tr) = dt
        .triggers
        .iter()
        .find(|t| t.name == e.trigger_name)
        .cloned()
    else {
        return Ok(());
    };
    if !tr.enforced {
        return Ok(());
    }
    let Some(ft) = eng
        .db
        .find_table(&e.fire_table, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(());
    };
    let tctx = TrigCtx {
        name: tr.name.clone(),
        table: e.fire_table.clone(),
        timing: tr.timing,
        event: e.event,
        args: tr.args.clone(),
        relid: ft.oid as i64,
        for_each_row: tr.for_each_row,
    };
    fire_one_trigger(
        eng,
        ctx,
        &tctx,
        &tr,
        &ft.columns,
        e.new_values.as_ref().map(|r| &r[..]),
        e.old_values.as_ref().map(|r| &r[..]),
    )
}

pub(crate) fn deferred_clear(eng: &Engine, session: u64) {
    eng.deferred_fk.borrow_mut().remove(&session);
}

/// Does a visible parent row carry `key` in the FK's ref columns?
/// Delegates to the shared scan, which also searches the referenced
/// table's partition leaves (a partitioned parent's own row store is
/// always empty — the pre-fix copy here missed every leaf key and
/// failed deferred COMMITs against partitioned parents, fkpart9).
fn parent_has_key(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    fk: &FkDef,
    key: &[Value],
) -> Result<bool, ExecError> {
    fk_parent_key_exists(eng, snap, own, session, fk, key, None)
}

fn fire_child(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    child: &str,
    fk_name: &str,
    key: &[Value],
) -> Result<(), ExecError> {
    let Some(t) = eng
        .db
        .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(()); // child dropped inside the transaction
    };
    let Some(fk) = t.fks.iter().find(|f| f.name == fk_name).cloned() else {
        return Ok(()); // constraint dropped inside the transaction
    };
    if !fk.enforced {
        return Ok(());
    }
    let meta = TableMeta::of(&t);
    let child_pos: Vec<usize> = fk
        .cols
        .iter()
        .map(|c| meta.column_index(c).expect("fk columns validated at DDL"))
        .collect();
    // Any visible child row still carrying the queued key?
    let present = t
        .rows
        .iter()
        .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        .any(|r| {
            child_pos
                .iter()
                .zip(key.iter())
                .all(|(&ci, kv)| &r.values[ci] == kv || fk_key_eq(&r.values[ci], kv))
        });
    if !present {
        return Ok(());
    }
    if key.iter().any(|v| matches!(v, Value::Null)) {
        // MATCH FULL: a partially-NULL key violates; SIMPLE/PARTIAL
        // keys with any NULL never violate (they are not queued).
        if fk.match_full && !key.iter().all(|v| matches!(v, Value::Null)) {
            return Err(exec_err(
                "23503",
                format!(
                    "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                    child, fk.name
                ),
            ));
        }
        return Ok(());
    }
    // v2.31: PERIOD FKs verify coverage of every surviving child
    // row carrying the queued key, not mere key presence.
    if let Some(pc) = &fk.period_col {
        let cppos = meta
            .column_index(pc)
            .expect("fk period col validated at DDL");
        for r in t
            .rows
            .iter()
            .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
        {
            let matches = child_pos
                .iter()
                .zip(key.iter())
                .all(|(&ci, kv)| fk_key_eq(&r.values[ci], kv));
            if !matches {
                continue;
            }
            let pval = &r.values[cppos];
            if matches!(pval, Value::Null) {
                continue;
            }
            let covered = crate::exec::constraint::fk_period_covered(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                &fk,
                key,
                pval,
                None,
                &[],
            )?;
            if !covered {
                return Err(exec_err(
                    "23503",
                    format!(
                        "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                        child, fk.name
                    ),
                ));
            }
        }
        return Ok(());
    }
    // v2.72: the queued key is the RAW child key; a cross-type FK
    // (composite/domain/enum column referencing a builtin-typed key)
    // must be cast to the referenced type before the parent scan —
    // invoking the cast function here is also what queues any
    // further deferred checks its DML produces (the fk_defer_main
    // case: the cast inserts a violating row into fk_defer_t2, whose
    // own queued check must then fire in the same flush).
    let mut write = Some(crate::exec::catalog::qwrite_from_ctx(
        &mut *ctx.writes,
        ctx.write_xid,
        ctx.level,
        ctx.default_toast_compression,
    ));
    let mut probe_row: Vec<Value> = t.columns.iter().map(|_| Value::Null).collect();
    for (&ci, kv) in child_pos.iter().zip(key.iter()) {
        probe_row[ci] = kv.clone();
    }
    let coerced_row = crate::exec::constraint::coerce_fk_row_for_fk(
        eng,
        ctx.snap,
        ctx.own,
        ctx.session,
        &meta,
        &fk,
        &probe_row,
        &mut write,
    )?;
    let coerced_key: Vec<Value> = child_pos
        .iter()
        .map(|&ci| coerced_row[ci].clone())
        .collect();
    if !parent_has_key(eng, ctx.snap, ctx.own, ctx.session, &fk, &coerced_key)? {
        return Err(exec_err(
            "23503",
            format!(
                "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
                child, fk.name
            ),
        ));
    }
    // v2.72: PG19's check locks the matched referenced row
    // (ri_LockPKTuple, LockTupleKeyShare), which a read-only
    // transaction forbids unless the referenced table is temporary
    // (foreign_key.sql's fp_fk_ro section: the deferred check at
    // COMMIT fails 25006 for a permanent parent, succeeds for a
    // temp one). The lock attempt happens only on a found tuple,
    // so this sits after the existence check.
    if ctx.read_only {
        let parent_is_temp = eng
            .db
            .temp_tables
            .get(&ctx.session)
            .is_some_and(|m| m.contains_key(&fk.ref_table));
        if !parent_is_temp {
            return Err(exec_err(
                "25006",
                "cannot execute SELECT FOR KEY SHARE in a read-only transaction".to_string(),
            ));
        }
    }
    Ok(())
}

fn fire_parent(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    parent: &str,
    child: &str,
    fk_name: &str,
    row_id: u64,
    old_values: &Row,
) -> Result<(), ExecError> {
    let Some(pt) = eng
        .db
        .find_table(parent, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(());
    };
    let Some(ct) = eng
        .db
        .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
        .cloned()
    else {
        return Ok(());
    };
    let Some(fk) = ct.fks.iter().find(|f| f.name == fk_name).cloned() else {
        return Ok(());
    };
    if !fk.enforced {
        return Ok(());
    }
    let parent_meta = TableMeta::of(&pt);
    // v2.55: `parent` may be an attached leaf with no pkey clone;
    // resolve the referenced column names from the root's meta.
    let ref_cols = if fk.ref_cols.is_empty() && parent_meta.pkey.is_none() {
        match eng
            .db
            .find_table(&fk.ref_table, ctx.snap, &ctx.all_xids, ctx.session)
        {
            Some(rt) => fk_ref_cols(&TableMeta::of(rt), &fk)?,
            None => fk_ref_cols(&parent_meta, &fk)?,
        }
    } else {
        fk_ref_cols(&parent_meta, &fk)?
    };
    let parent_pos: Vec<usize> = ref_cols
        .iter()
        .map(|c| pt.column_index(c).expect("fk ref cols validated at DDL"))
        .collect();
    let old_key: Vec<Value> = parent_pos.iter().map(|&i| old_values[i].clone()).collect();
    // Key restored (or never actually removed)? Nothing to do. The
    // search goes through the referenced table's whole partition
    // tree (parent_has_key), not just this leaf's rows.
    // v2.31: PERIOD FKs skip the shortcut — a surviving scalar key
    // can still have lost PERIOD coverage; plan_fk_cascade's
    // coverage check decides.
    if fk.period_col.is_none()
        && parent_has_key(eng, ctx.snap, ctx.own, ctx.session, &fk, &old_key)?
    {
        return Ok(());
    }
    // The referenced row's current image: still present (an UPDATE
    // moved the key) or gone (a DELETE).
    let new_values: Option<Row> = pt
        .rows
        .iter()
        .find(|r| r.id == row_id && row_visible(r, ctx.snap, &ctx.all_xids))
        .map(|r| r.values.clone());
    // Force this FK immediate while its action is planned, so the
    // planner does not re-queue the very entry being fired.
    // v2.55: the guard covers the whole partition family — every
    // clone of this constraint (same name, referencing the same
    // parent root) must plan immediately during the fire, or firing
    // one clone's entry just queues the next clone's, ping-ponging
    // until the drain cap (the fkpart3 deferred-delete hang).
    let family: Vec<String> =
        crate::exec::constraint::fks_referencing(eng, ctx.snap, ctx.own, ctx.session, parent)
            .into_iter()
            .filter(|(_, f)| f.name == fk_name)
            .map(|(t, _)| t)
            .collect();
    {
        let mut map = eng.deferred_fk.borrow_mut();
        let st = map.entry(ctx.session).or_default();
        for t in &family {
            st.firing.insert((t.clone(), fk_name.to_string()));
        }
        st.firing.insert((child.to_string(), fk_name.to_string()));
    }
    let mut out = FkCascade::default();
    let planned = plan_fk_cascade(
        eng,
        ctx.snap,
        ctx.own,
        ctx.session,
        ctx.role,
        ctx.level,
        parent,
        &parent_meta,
        &[(row_id, old_values.clone(), new_values)],
        0,
        &mut out,
        &[],
    );
    {
        let mut map = eng.deferred_fk.borrow_mut();
        if let Some(st) = map.get_mut(&ctx.session) {
            st.firing.remove(&(child.to_string(), fk_name.to_string()));
            for t in &family {
                st.firing.remove(&(t.clone(), fk_name.to_string()));
            }
        }
    }
    planned?;
    apply_fk_cascade(eng, ctx, out)
}

/// Fire queued deferred checks. `only == None` fires everything;
/// otherwise only the named (child, constraint) pairs. Firing can
/// queue fresh entries (a deferred cascade child), so loop until
/// the selected set is drained; the round cap mirrors the cascade
/// depth guard's spirit.
pub(crate) fn flush_deferred_fk(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    only: Option<&HashSet<(String, String)>>,
) -> Result<(), ExecError> {
    for _round in 0..64 {
        let batch: Vec<PendingFk> = {
            let mut map = eng.deferred_fk.borrow_mut();
            let Some(st) = map.get_mut(&ctx.session) else {
                return Ok(());
            };
            let mut taken = Vec::new();
            let mut kept = Vec::new();
            for e in std::mem::take(&mut st.queue) {
                let hit = match (&e, only) {
                    (_, None) => true,
                    (PendingFk::Child { child, fk_name, .. }, Some(set)) => {
                        set.contains(&(child.clone(), fk_name.clone()))
                    }
                    (PendingFk::Parent { child, fk_name, .. }, Some(set)) => {
                        set.contains(&(child.clone(), fk_name.clone()))
                    }
                    (PendingFk::Unique { table, con_name }, Some(set)) => {
                        set.contains(&(table.clone(), con_name.clone()))
                    }
                    (PendingFk::Excl { table, con_name }, Some(set)) => {
                        set.contains(&(table.clone(), con_name.clone()))
                    }
                };
                if hit {
                    taken.push(e);
                } else {
                    kept.push(e);
                }
            }
            st.queue = kept;
            taken
        };
        if batch.is_empty() {
            // v2.09: drain queued constraint-trigger firings whose
            // (table, trigger) matches the selection, in queue order.
            let tbatch: Vec<PendingTrig> = {
                let mut map = eng.deferred_fk.borrow_mut();
                let Some(st) = map.get_mut(&ctx.session) else {
                    return Ok(());
                };
                let mut taken = Vec::new();
                let mut kept = Vec::new();
                for e in std::mem::take(&mut st.trig_queue) {
                    let hit = match only {
                        None => true,
                        Some(set) => set.contains(&(e.def_table.clone(), e.trigger_name.clone())),
                    };
                    if hit {
                        taken.push(e);
                    } else {
                        kept.push(e);
                    }
                }
                st.trig_queue = kept;
                taken
            };
            if tbatch.is_empty() {
                return Ok(());
            }
            for e in tbatch {
                fire_queued_trigger(eng, ctx, &e)?;
            }
            // Firing a trigger body cannot queue FK entries in this
            // engine (bodies have no DML), but loop once more for
            // symmetry with the FK drain above.
            continue;
        }
        for e in batch {
            match e {
                PendingFk::Child {
                    child,
                    fk_name,
                    key,
                } => {
                    fire_child(eng, ctx, &child, &fk_name, &key)?;
                }
                PendingFk::Parent {
                    parent,
                    child,
                    fk_name,
                    row_id,
                    old_values,
                } => {
                    fire_parent(eng, ctx, &parent, &child, &fk_name, row_id, &old_values)?;
                }
                PendingFk::Unique { table, con_name } => {
                    fire_unique(eng, ctx, &table, &con_name)?;
                }
                PendingFk::Excl { table, con_name } => {
                    fire_excl(eng, ctx, &table, &con_name)?;
                }
            }
        }
    }
    Err(exec_err(
        "54000",
        "deferred foreign key queue did not drain".to_string(),
    ))
}

/// v2.07: one resolved constraint in the SET CONSTRAINTS universe.
enum ConRes {
    Fk(FkDef),
    Unique(UniqueDef),
    /// v2.44: an EXCLUDE constraint.
    Excl(ExclDef),
    /// v2.09: a constraint trigger (SET CONSTRAINTS resolves trigger
    /// names in PG — they ARE constraints for this purpose).
    Trig(crate::sql::TriggerDef),
    /// CHECK / NOT NULL constraints: they resolve (so an unknown-name
    /// 42704 is not raised) but can never be deferrable (55000).
    Other,
}

impl ConRes {
    fn deferrable(&self) -> bool {
        match self {
            ConRes::Fk(f) => f.deferrable,
            ConRes::Unique(u) => u.deferrable,
            ConRes::Excl(x) => x.deferrable,
            ConRes::Trig(t) => t.deferrable,
            ConRes::Other => false,
        }
    }
    fn name(&self) -> &str {
        match self {
            ConRes::Fk(f) => &f.name,
            ConRes::Unique(u) => &u.name,
            ConRes::Excl(x) => &x.name,
            ConRes::Trig(t) => &t.name,
            ConRes::Other => "",
        }
    }
}

/// Every constraint visible to the session, permanent and temp —
/// the SET CONSTRAINTS resolution universe. FKs and (v2.07) UNIQUE /
/// PK constraints carry their real deferrable flags; other kinds
/// resolve so the not-deferrable error is PG's 55000, not 42704.
fn all_constraints(eng: &Engine, ctx: &StmtCtx) -> Vec<(String, String, ConRes)> {
    let mut out = Vec::new();
    let mut push_table = |name: &str, t: &Table| {
        for fk in &t.fks {
            out.push((name.to_string(), fk.name.clone(), ConRes::Fk(fk.clone())));
        }
        for c in &t.checks {
            out.push((name.to_string(), c.name.clone(), ConRes::Other));
        }
        for u in &t.uniques {
            out.push((name.to_string(), u.name.clone(), ConRes::Unique(u.clone())));
        }
        if let Some(p) = &t.pkey {
            out.push((name.to_string(), p.name.clone(), ConRes::Unique(p.clone())));
        }
        for x in &t.excls {
            out.push((name.to_string(), x.name.clone(), ConRes::Excl(x.clone())));
        }
        for tr in &t.triggers {
            if tr.is_constraint {
                out.push((name.to_string(), tr.name.clone(), ConRes::Trig(tr.clone())));
            }
        }
    };
    for (name, versions) in &eng.db.tables {
        if let Some(t) = versions
            .iter()
            .find(|t| crate::storage::table_visible(t, ctx.snap, &ctx.all_xids))
        {
            push_table(name, t);
        }
    }
    if let Some(tmps) = eng.db.temp_tables.get(&ctx.session) {
        for (name, t) in tmps {
            push_table(name, t);
        }
    }
    out
}

/// SET CONSTRAINTS {ALL | name [, ...]} {DEFERRED | IMMEDIATE}
/// (PG19 trigger.c AfterTriggerSetState): unknown name 42704,
/// non-deferrable 55000. IMMEDIATE fires the selected queue entries
/// now; DEFERRED only flips modes for the rest of the transaction.
pub(crate) fn exec_set_constraints(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    names: &Option<Vec<String>>,
    deferred: bool,
) -> Result<ExecResult, ExecError> {
    let universe = all_constraints(eng, ctx);
    let mut targets: Vec<(String, String)> = Vec::new();
    match names {
        None => {
            for (t, _, res) in &universe {
                if res.deferrable() {
                    targets.push((t.clone(), res.name().to_string()));
                }
            }
        }
        Some(list) => {
            for raw in list {
                let (qual, base) = match raw.rsplit_once('.') {
                    Some((q, b)) => (Some(q), b),
                    None => (None, raw.as_str()),
                };
                let matches: Vec<&(String, String, ConRes)> = universe
                    .iter()
                    .filter(|(t, cname, _)| {
                        cname == base
                            && qual.is_none_or(|q| {
                                t.rsplit_once('.').is_some_and(|(s, _)| s == q) || t == q
                            })
                    })
                    .collect();
                if matches.is_empty() {
                    return Err(exec_err(
                        "42704",
                        format!("constraint \"{}\" does not exist", base),
                    ));
                }
                if !matches.iter().any(|(_, _, res)| res.deferrable()) {
                    return Err(exec_err(
                        "55000",
                        format!("constraint \"{}\" is not deferrable", base),
                    ));
                }
                for (t, _, res) in matches {
                    if res.deferrable() {
                        targets.push((t.clone(), res.name().to_string()));
                    }
                }
            }
        }
    }
    {
        let mut map = eng.deferred_fk.borrow_mut();
        let st = map.entry(ctx.session).or_default();
        for k in &targets {
            st.modes.insert(k.clone(), deferred);
        }
    }
    if !deferred {
        let set: HashSet<(String, String)> = targets.into_iter().collect();
        flush_deferred_fk(eng, ctx, Some(&set))?;
    }
    Ok(ExecResult::Command {
        tag: "SET CONSTRAINTS".to_string(),
    })
}

/// v2.15: the table holding a pending deferred FK event for
/// constraint `fk_name`, if any (PG19's pending after-trigger
/// events check behind ATExecDropConstraint's 55000).
pub(crate) fn pending_fk_event_table(eng: &Engine, session: u64, fk_name: &str) -> Option<String> {
    let map = eng.deferred_fk.borrow();
    let st = map.get(&session)?;
    for p in &st.queue {
        match p {
            PendingFk::Child {
                child, fk_name: n, ..
            } if n == fk_name => {
                return Some(child.clone());
            }
            PendingFk::Parent {
                child, fk_name: n, ..
            } if n == fk_name => {
                return Some(child.clone());
            }
            _ => {}
        }
    }
    None
}
