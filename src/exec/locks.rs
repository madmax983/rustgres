// v2.67: pg_locks (virtual) + the per-session relation-lock registry
// behind it (PG19 lock.c / lmgr). The engine takes no real locks for
// DDL (single-writer statement execution), but PG19's regression
// suite probes the lock manager's *bookkeeping*: which lock modes a
// transaction holds on which relations after each ALTER form. This
// module records exactly those modes, at the PG19 lock levels
// (tablecmds.c / lockdefs.h), for the statement forms the suite
// probes, and materializes them as the pg_locks system view.
//
// Registry discipline: thread-local (thread-per-connection, like
// NOTICE_SINK / SESSION_REPLICA), keyed by (session, xid). Recording
// under a new xid replaces the previous transaction's entries, and
// the scan only ever reads the CURRENT statement's (session, xid)
// slice, so a committed/rolled-back transaction's locks are invisible
// even before the next write replaces them. Locks merge per relation
// keeping the strongest mode (PG lock-level order), which is also
// what the suite's max(mode::lockmodes) probes observe.
//
// Only the current backend's locks are modeled: pg_locks rows for
// other sessions do not exist here (single-session probes only; the
// advisory-lock probes filter locktype='advisory', which stays empty
// because advisory lock functions are not implemented).
use super::*;

// PG19 lock modes (lockdefs.h), in strength order.
pub(crate) const LOCK_ACCESS_SHARE: u8 = 1;
pub(crate) const LOCK_ROW_SHARE: u8 = 2;
pub(crate) const LOCK_ROW_EXCLUSIVE: u8 = 3;
pub(crate) const LOCK_SHARE_UPDATE_EXCLUSIVE: u8 = 4;
pub(crate) const LOCK_SHARE: u8 = 5;
pub(crate) const LOCK_SHARE_ROW_EXCLUSIVE: u8 = 6;
pub(crate) const LOCK_EXCLUSIVE: u8 = 7;
pub(crate) const LOCK_ACCESS_EXCLUSIVE: u8 = 8;

pub(crate) fn lock_mode_name(mode: u8) -> &'static str {
    match mode {
        LOCK_ACCESS_SHARE => "AccessShareLock",
        LOCK_ROW_SHARE => "RowShareLock",
        LOCK_ROW_EXCLUSIVE => "RowExclusiveLock",
        LOCK_SHARE_UPDATE_EXCLUSIVE => "ShareUpdateExclusiveLock",
        LOCK_SHARE => "ShareLock",
        LOCK_SHARE_ROW_EXCLUSIVE => "ShareRowExclusiveLock",
        LOCK_EXCLUSIVE => "ExclusiveLock",
        LOCK_ACCESS_EXCLUSIVE => "AccessExclusiveLock",
        _ => "NoLock",
    }
}

#[derive(Default)]
struct LockReg {
    session: u64,
    xid: u64,
    /// (relation oid, strongest mode held)
    rels: Vec<(u32, u8)>,
}

thread_local! {
    static LOCK_REG: RefCell<LockReg> = RefCell::new(LockReg::default());
}

/// Record (or strengthen) this transaction's lock on a relation.
pub(crate) fn record_relation_lock(session: u64, xid: u64, oid: u32, mode: u8) {
    if oid == 0 || mode == 0 {
        return;
    }
    LOCK_REG.with(|r| {
        let mut reg = r.borrow_mut();
        if reg.session != session || reg.xid != xid {
            reg.session = session;
            reg.xid = xid;
            reg.rels.clear();
        }
        if let Some(e) = reg.rels.iter_mut().find(|(o, _)| *o == oid) {
            if mode > e.1 {
                e.1 = mode;
            }
        } else {
            reg.rels.push((oid, mode));
        }
    });
}

fn current_relation_locks(session: u64, xid: u64) -> Vec<(u32, u8)> {
    LOCK_REG.with(|r| {
        let reg = r.borrow();
        if reg.session == session && reg.xid == xid {
            reg.rels.clone()
        } else {
            Vec::new()
        }
    })
}

/// The backend pid formula shared with pg_backend_pid (pgstat.rs).
pub(crate) fn backend_pid(session: u64) -> i64 {
    2000 + (session % 100000) as i64
}

/// PG19 virtualtransaction display for this backend's current
/// transaction: "<pid>/<xid>" is this engine's stand-in for PG's
/// (proc number, local transaction id) pair — only self-consistency
/// is observable (the my_locks view equates the pg_locks rows'
/// virtualtransaction with the transactionid lock row's).
fn virtual_xid(session: u64, xid: u64) -> String {
    format!("{}/{}", backend_pid(session), xid % 1_000_000_000)
}

/// Resolve a relation name (table / temp table / index / view) to the
/// OID pg_class reports for it, or None.
pub(crate) fn lock_relation_oid(
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
    name: &str,
) -> Option<u32> {
    if let Some(t) = db.find_table(name, snap, &[own], session) {
        return Some(t.oid);
    }
    let defs = visible_index_defs(db, snap, own, session);
    let oids = index_oid_map_from(db, &defs);
    // Index defs are keyed by storage key; match on def name or key.
    for d in &defs {
        if d.name == name || d.name.rsplit('.').next() == Some(name) {
            return oids.get(&d.name).copied().map(|v| v as u32);
        }
    }
    if let Some(k) = db.resolve_view_key(name, snap, own) {
        return Some(name_oid(&k));
    }
    None
}

/// The OID of the index backing table `table_key`'s PRIMARY KEY, if
/// it has one (PG19: ADD FOREIGN KEY / VALIDATE take AccessShareLock
/// on the unique index used for the referenced-column lookup), given
/// an already-fetched `visible_index_defs` list and its OID map. Both
/// call sites resolve two tables' PKs per action, so the list/map is
/// fetched once by the caller and shared, instead of each lookup
/// rebuilding (clone + sort the whole database's index list) its own.
fn pk_index_oid_from(
    defs: &[IndexDef],
    oids: &std::collections::HashMap<String, i64>,
    db: &Database,
    snap: &Snapshot,
    own: u64,
    session: u64,
    table_key: &str,
) -> Option<u32> {
    let t = db.find_table(table_key, snap, &[own], session)?;
    let pk = t.pkey.as_ref()?;
    for d in defs {
        if d.table == table_key && d.name == pk.name {
            return oids.get(&d.name).copied().map(|v| v as u32);
        }
    }
    None
}

/// Record the lock on a table's TOAST relation, if it has one (PG19
/// ATExecSetRelOptions locks the toast table at the same level).
fn record_toast_lock(db: &Database, snap: &Snapshot, ctx: &StmtCtx, table_key: &str, mode: u8) {
    if let Some(t) = db.find_table(table_key, snap, &ctx.all_xids, ctx.session) {
        if t.toast_relid != 0 {
            record_relation_lock(ctx.session, ctx.own, t.toast_relid, mode);
        }
    }
}

/// v2.67: record the relation locks for one executed ALTER TABLE /
/// ALTER VIEW action, at PG19's lock levels (tablecmds.c). Called
/// only after the action succeeded. `name` is the statement's target
/// as written; for RenameTo the lock lands on the NEW name.
pub(crate) fn record_alter_locks(eng: &Engine, ctx: &StmtCtx, name: &str, action: &AlterAction) {
    let db = &eng.db;
    let snap = ctx.snap;
    let (session, xid) = (ctx.session, ctx.own);
    let rec = |n: &str, mode: u8| {
        if let Some(oid) = lock_relation_oid(db, snap, ctx.own, session, n) {
            record_relation_lock(session, xid, oid, mode);
        }
    };
    match action {
        AlterAction::RenameTo { new_name } => {
            rec(new_name, LOCK_ACCESS_EXCLUSIVE);
        }
        AlterAction::SetRelOptions { .. } | AlterAction::ResetRelOptions { .. } => {
            // Views take AccessExclusiveLock (view.c); tables take
            // ShareUpdateExclusiveLock plus the toast table.
            if db.find_table(name, snap, &ctx.all_xids, session).is_some() {
                rec(name, LOCK_SHARE_UPDATE_EXCLUSIVE);
                record_toast_lock(db, snap, ctx, name, LOCK_SHARE_UPDATE_EXCLUSIVE);
            } else {
                rec(name, LOCK_ACCESS_EXCLUSIVE);
            }
        }
        AlterAction::ClusterOn { index } => {
            rec(name, LOCK_SHARE_UPDATE_EXCLUSIVE);
            if let Some(idx) = index {
                rec(idx, LOCK_SHARE_UPDATE_EXCLUSIVE);
            }
        }
        AlterAction::AlterColumnSetStatistics { .. }
        | AlterAction::AlterColumnSetOptions { .. } => {
            rec(name, LOCK_SHARE_UPDATE_EXCLUSIVE);
        }
        AlterAction::AddConstraint { fk: Some(fk), .. } => {
            rec(name, LOCK_SHARE_ROW_EXCLUSIVE);
            rec(&fk.ref_table, LOCK_SHARE_ROW_EXCLUSIVE);
            // The referenced table's unique index is opened for the
            // constraint check (AccessShareLock) in both the VALID
            // and NOT VALID forms; a validating ADD also scans the
            // referencing table through its own PK index. Both PK
            // lookups share one visible_index_defs/oid-map fetch
            // instead of each rebuilding it from scratch.
            let defs = visible_index_defs(db, snap, ctx.own, session);
            let oids = index_oid_map_from(db, &defs);
            if let Some(oid) =
                pk_index_oid_from(&defs, &oids, db, snap, ctx.own, session, &fk.ref_table)
            {
                record_relation_lock(session, xid, oid, LOCK_ACCESS_SHARE);
            }
            if !fk.not_valid {
                if let Some(oid) = pk_index_oid_from(&defs, &oids, db, snap, ctx.own, session, name)
                {
                    record_relation_lock(session, xid, oid, LOCK_ACCESS_SHARE);
                }
            }
        }
        AlterAction::ValidateConstraint { name: con } => {
            rec(name, LOCK_SHARE_UPDATE_EXCLUSIVE);
            // For an FK constraint, PG19 validates with RowShareLock
            // on the referenced table and AccessShareLock on both
            // sides' PK indexes.
            let fk = db
                .find_table(name, snap, &ctx.all_xids, session)
                .and_then(|t| t.fks.iter().find(|f| &f.name == con).cloned());
            if let Some(fk) = fk {
                rec(&fk.ref_table, LOCK_ROW_SHARE);
                let defs = visible_index_defs(db, snap, ctx.own, session);
                let oids = index_oid_map_from(db, &defs);
                if let Some(oid) =
                    pk_index_oid_from(&defs, &oids, db, snap, ctx.own, session, &fk.ref_table)
                {
                    record_relation_lock(session, xid, oid, LOCK_ACCESS_SHARE);
                }
                if let Some(oid) = pk_index_oid_from(&defs, &oids, db, snap, ctx.own, session, name)
                {
                    record_relation_lock(session, xid, oid, LOCK_ACCESS_SHARE);
                }
            }
        }
        _ => {
            rec(name, LOCK_ACCESS_EXCLUSIVE);
        }
    }
}

pub(crate) fn pg_locks_schema() -> Vec<QCol> {
    [
        ("locktype", ColType::Text),
        ("database", ColType::Oid),
        ("relation", ColType::Oid),
        ("page", ColType::Int),
        ("tuple", ColType::Tid),
        ("virtualxid", ColType::Text),
        ("transactionid", ColType::Xid),
        ("classid", ColType::Oid),
        ("objid", ColType::Oid),
        ("objsubid", ColType::SmallInt),
        ("virtualtransaction", ColType::Text),
        ("pid", ColType::Int),
        ("mode", ColType::Text),
        ("granted", ColType::Bool),
        ("fastpath", ColType::Bool),
        ("waitstart", ColType::Timestamptz),
    ]
    .into_iter()
    .map(|(n, ty)| QCol {
        qual: "pg_locks".to_string(),
        name: n.to_string(),
        ty,
        hidden: false,
        src_ord: 0,
    })
    .collect()
}

/// Materialize pg_locks for the current backend: the virtualxid and
/// transactionid rows every xid-holding transaction has in PG19,
/// plus this transaction's recorded relation locks. Other locktypes
/// (advisory, object, userlock, ...) have no rows — nothing in this
/// engine takes them.
pub(crate) fn pg_locks_scan(q: &Q) -> (Vec<QCol>, Vec<QRow>) {
    let schema = pg_locks_schema();
    let vxid = virtual_xid(q.session, q.own);
    let pid = backend_pid(q.session);
    let mut rows = Vec::new();
    let base = |locktype: &str,
                relation: Value,
                virtualxid_v: Value,
                transactionid: Value,
                mode: &str|
     -> Vec<Value> {
        vec![
            Value::text(locktype),
            Value::Int(5), // the engine's single database (pg_database oid)
            relation,
            Value::Null,
            Value::Null,
            virtualxid_v,
            transactionid,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::text(vxid.clone()),
            Value::Int(pid),
            Value::text(mode),
            Value::Bool(true),
            Value::Bool(false),
            Value::Null,
        ]
    };
    rows.push(QRow {
        cells: Row::new(base(
            "virtualxid",
            Value::Null,
            Value::text(vxid.clone()),
            Value::Null,
            "ExclusiveLock",
        )),
        prov: Vec::new(),
    });
    rows.push(QRow {
        cells: Row::new(base(
            "transactionid",
            Value::Null,
            Value::Null,
            Value::Int(q.own as i64),
            "ExclusiveLock",
        )),
        prov: Vec::new(),
    });
    for (oid, mode) in current_relation_locks(q.session, q.own) {
        rows.push(QRow {
            cells: Row::new(base(
                "relation",
                Value::Int(oid as i64),
                Value::Null,
                Value::Null,
                lock_mode_name(mode),
            )),
            prov: Vec::new(),
        });
    }
    (schema, rows)
}
