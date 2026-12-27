//! v0.5 transaction core: MVCC statement execution, commit/abort paths,
//! savepoints, VACUUM, and the snapshot helper shared with the extended
//! protocol's parameter resolution.

use std::collections::HashMap;
use std::collections::HashSet;
use std::io::{self, BufWriter, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::copy;
use crate::exec::{self, ExecError, ExecResult, StmtCtx};
use crate::protocol::{Cursor, MsgBuilder, read_message, read_startup};
use crate::repl;
use crate::sql::{self, CopyFormat, CopyOptions, FetchDir, IsolationLevel, SetValue, Stmt};
use crate::storage::{ColType, Engine, Row, Snapshot, Value, WriteOp, undo_write_op};
use crate::wal::{self, Wal};

/// Buffered sink for server→client traffic. Reads still go through the
/// raw `TcpStream`; every message-loop iteration ends with a `flush()`.
pub(crate) type Writer = BufWriter<TcpStream>;

const SSL_REQUEST_CODE: i32 = 80877103;
/// v0.12: CancelRequest's magic protocol number. We don't support query
/// cancellation — PG would forward this to the target backend; we close
/// quietly instead (documented in README limitations).
const CANCEL_REQUEST_CODE: i32 = 80877102;
const PROTOCOL_V3: i32 = 196608;

/// A prepared statement created by SQL-level PREPARE (parameters bound
/// by EXECUTE). Separate namespace from the extended-protocol `stmts`.
#[derive(Clone)]
struct SqlPrepared {
    /// Declared parameter types (arity-checked at EXECUTE).
    types: Vec<String>,
    stmt: Stmt,
}

/// A prepared statement created by Parse (parameters not yet bound).
#[derive(Clone)]
struct Prepared {
    /// None = the Parse query string was empty.
    stmt: Option<Stmt>,
    /// Parameter OIDs declared in the Parse message (may be empty/partial).
    declared_oids: Vec<i32>,
}

/// A portal created by Bind: prepared statement with parameters already
/// substituted, plus any suspended SELECT rows for row-limited Execute.
struct Portal {
    stmt_name: String,
    /// None = empty query. Parameters substituted at Bind time.
    stmt: Option<Stmt>,
    pending: Option<PendingRows>,
    done: bool,
    last_tag: Option<String>,
    /// v0.8: the portal ran EXPLAIN — its completion tag is "EXPLAIN".
    explain: bool,
    /// v0.10: the portal ran INSERT/UPDATE/DELETE — its completion tag.
    dml_tag: Option<String>,
}

struct PendingRows {
    rows: Vec<Row>,
    pos: usize,
}

pub(crate) struct Session {
    /// Stable per-connection id (v0.9: session-local currval()).
    sid: u64,
    /// v0.11: authenticated role name (lowercased). Every statement's
    /// privilege checks key off this.
    role: String,
    /// v1.07: session user at authentication time (lowercased). `SET
    /// ROLE` changes `role`; `RESET ROLE` / `SET ROLE NONE` restore it
    /// (PG19: the role GUC resets to the session user).
    session_user: String,
    /// v1.95: the authenticated user, immutable for the connection.
    /// `SET SESSION AUTHORIZATION` rewrites `session_user` (and
    /// `role`); RESET / DEFAULT restores this value (PG19
    /// AuthenticatedUserId).
    auth_user: String,
    /// v1.07: validated-but-unmodeled session GUCs (planner knobs like
    /// `enable_seqscan`, formatting knobs like `extra_float_digits`).
    /// Values are PG19-validated and stored in canonical text form;
    /// absence means the compiled default (see `guc_default`). The
    /// transaction GUC stack reverts in-transaction changes, like PG.
    gucs: HashMap<String, String>,
    stmts: HashMap<String, Prepared>,
    portals: HashMap<String, Portal>,
    /// v0.74: SQL-level `PREPARE name AS ...` statements, separate from
    /// the extended-protocol namespace (like PostgreSQL).
    sql_prepared: HashMap<String, SqlPrepared>,
    /// After an extended-protocol error: discard input until Sync.
    in_error: bool,
    /// Explicit transaction state; None = autocommit.
    txn: Option<Txn>,
    /// v0.16: open SQL cursors (DECLARE), keyed by cursor name.
    cursors: HashMap<String, SqlCursor>,
    // --- v0.17: session transaction defaults ---------------------------
    // SET SESSION CHARACTERISTICS AS TRANSACTION ... stores the defaults
    // for the next explicit transaction (like PG). None = not specified.
    default_txn_level: Option<IsolationLevel>,
    default_txn_read_only: Option<bool>,
    default_txn_deferrable: Option<bool>,
    // v0.17: SET TRANSACTION outside a transaction block stores
    // characteristics for the NEXT transaction only (one-shot).
    next_txn_level: Option<IsolationLevel>,
    next_txn_read_only: Option<bool>,
    next_txn_deferrable: Option<bool>,
    /// v0.29: `bytea_output` GUC (hex|escape). Controls bytea wire output
    /// format, like PG. Default is hex.
    bytea_output: crate::storage::ByteaOutput,
    /// v0.41: `default_toast_compression` GUC (PG19 enum GUC). Which
    /// compressor TOAST uses for columns without an explicit
    /// `COMPRESSION` method. Default is pglz.
    default_toast_compression: crate::storage::ToastCompression,
    /// v1.00: notices (e.g. `RAISE NOTICE` from trigger bodies)
    /// pending delivery to the client. Execution paths append here;
    /// the protocol handlers drain and send them as NoticeResponse
    /// ('N') before the completion tag.
    pending_notices: Vec<String>,
    /// v1.04: WARNING-severity notices pending delivery (see
    /// `queue_warning`); drained alongside `pending_notices`.
    pending_warnings: Vec<String>,
    /// v0.81: parsed-AST cache for the extended protocol. Keyed by the
    /// exact query text of a Parse message; each entry records the
    /// catalog epoch it was parsed under. A hit (epoch matches) skips
    /// `sql::parse_statement` entirely and clones the cached `Stmt`;
    /// parameter substitution still happens fresh per Bind. Bounded
    /// (`PARSE_CACHE_CAP`); `parse_cache_order` is FIFO eviction order.
    parse_cache: HashMap<String, CachedParse>,
    parse_cache_order: std::collections::VecDeque<String>,
    /// v0.81: parse-cache hit/miss counters (for benchmarks/tests).
    parse_cache_hits: u64,
    parse_cache_misses: u64,
}

/// v0.81: one cached parsed statement: the AST plus the catalog epoch it
/// was parsed under. `Stmt` is purely syntactic, so the epoch is
/// conservative invalidation (mirrors PG's plan-cache versioning).
struct CachedParse {
    epoch: u64,
    stmt: Stmt,
}

/// v0.81: maximum parsed ASTs cached per session.
const PARSE_CACHE_CAP: usize = 256;

/// v0.17: honest version identity. rustgres reports its OWN version, not
/// a PostgreSQL version it claims to be: the server speaks protocol 3.0
/// but is not feature-identical to any PG release, so advertising "16.0"
/// was misleading (it implied PG 16 compatibility we do not have).
/// `SERVER_VERSION_NUM` applies PG's XXYYZZ scheme to our own version.
/// `SHOW server_version`, `SHOW server_version_num`, `version()`, and the
/// startup ParameterStatus all read these constants so they agree.
/// v0.18-repair: the startup banners in main.rs/wal.rs now read this
/// constant too, instead of hardcoding a stale version string.
pub(crate) const SERVER_VERSION: &str = "0.20.0";
pub(crate) const SERVER_VERSION_NUM: &str = "2000";

/// Connection ids; process-local is fine (currval is in-memory only).
static NEXT_SID: AtomicU64 = AtomicU64::new(1);

/// One explicit transaction: an xid registered in the engine, an optional
/// fixed snapshot (REPEATABLE READ / SERIALIZABLE), and the log of
/// uncommitted writes. There is no private database copy: uncommitted
/// versions live in the shared tables stamped with our xid, invisible to
/// every other snapshot.
struct Txn {
    xid: u64,
    level: IsolationLevel,
    /// v0.15: READ ONLY / READ WRITE mode (None = not specified).
    /// v0.17: enforced — writes fail with 25006 (see
    /// `check_read_only` in run_statement).
    read_only: Option<bool>,
    /// v0.15: [NOT] DEFERRABLE mode (None = not specified).
    /// Parsed for PostgreSQL compatibility; not yet enforced.
    deferrable: Option<bool>,
    /// Pinned at the first data statement for RR/SERIALIZABLE.
    snapshot: Option<Snapshot>,
    /// v1.86: transaction start time (micros since epoch) pinning
    /// now()/transaction_timestamp() and 'now' input (PG semantics);
    /// 0 = not yet pinned (set on the first statement).
    start_micros: i64,
    /// v1.07: PG19's `FirstSnapshotSet` — set when the first statement
    /// snapshot is taken inside this transaction. `SET TRANSACTION`'s
    /// check hooks forbid characteristic changes afterwards (and in a
    /// subtransaction), like PG19.
    first_snapshot_set: bool,
    /// Uncommitted writes, in order: the undo log (abort / ROLLBACK TO)
    /// and the commit-time WAL source.
    writes: Vec<WriteOp>,
    /// (name, writes.len(), row-lock count) stack for SAVEPOINT: rolling
    /// back to a savepoint undoes staged writes AND releases the row locks
    /// taken after it, like Postgres.
    savepoints: Vec<(String, usize, usize)>,
    /// v1.21: subtransaction xid scopes for PG19 savepoint xmin semantics,
    /// in lockstep with `savepoints` (one entry per savepoint). Each scope
    /// gets its own xid (eagerly via `alloc_xid` at SAVEPOINT); writes made
    /// inside the savepoint stamp this xid as their xmin, like PG19's
    /// `GetCurrentTransactionId` returning the subtransaction's xid.
    /// ROLLBACK TO SAVEPOINT replaces the named scope with a fresh xid
    /// (PG19 aborts the subtransaction and restarts it with the same name),
    /// so post-rollback writes get a NEW xid. RELEASE drops the scope.
    /// Sub-xids are deliberately NOT registered in `txns.active` (documented
    /// v1.21: sub-xid stack for the current savepoint scope, in lockstep
    /// with `savepoints`. The innermost xid is stamped on new row
    /// versions (PG19 `GetCurrentTransactionId`). Truncated on RELEASE
    /// and ROLLBACK TO.
    sub_xids: Vec<u64>,
    /// v1.21: every sub-xid ever allocated by this transaction, in
    /// allocation order. Never truncated until transaction end — a
    /// released savepoint's rows remain visible to (and undoable by)
    /// the transaction, so their xids must stay in the ownership set.
    owned_xids: Vec<u64>,
    /// v0.16: cursor marks in lockstep with `savepoints`.
    cursor_marks: Vec<CursorMark>,
    /// A failed statement aborts the transaction (Postgres semantics):
    /// only ROLLBACK / ROLLBACK TO / COMMIT are accepted afterwards.
    failed: bool,
    /// v1.04: PG19's implicit transaction block for a multi-statement
    /// simple Query: the Query's commands run in one transaction that
    /// commits when the Query string is exhausted. COMMIT/ROLLBACK
    /// inside it end the block with a WARNING and start a fresh one;
    /// BEGIN converts it to a regular transaction; savepoint commands
    /// are rejected, like PostgreSQL.
    implicit: bool,
    /// v0.66: GUC change stack for SET / SET LOCAL / RESET transaction
    /// semantics (PG19 guc.c: GUC_ACTION_SET persists at commit but
    /// reverts on abort; GUC_ACTION_LOCAL reverts at commit AND abort).
    /// Each entry records the value in effect when the change was made.
    guc_stack: Vec<GucStackEntry>,
    /// v0.66: `guc_stack` lengths in lockstep with `savepoints` — a
    /// ROLLBACK TO SAVEPOINT cancels SET/SET LOCAL effects made after
    /// the savepoint, like Postgres.
    guc_marks: Vec<usize>,
    /// v1.07: transaction characteristics (read_only, level,
    /// deferrable) at each savepoint, in lockstep with `savepoints` —
    /// PG19 restores the parent's characteristics on both ROLLBACK TO
    /// and RELEASE SAVEPOINT.
    txn_char_marks: Vec<(Option<bool>, IsolationLevel, Option<bool>)>,
    /// v2.06: deferred-FK (queue length, SET CONSTRAINTS modes)
    /// snapshots in lockstep with `savepoints` — ROLLBACK TO
    /// truncates the queue and restores the modes, like PG19.
    deferred_marks: Vec<(
        usize,
        std::collections::HashMap<(String, String), bool>,
        usize,
    )>,
    /// v2.34: pg_stat_* xact-counter snapshots in lockstep with
    /// `savepoints` — ROLLBACK TO applies the pgstat generation /
    /// dead-tuple rules against the named mark, like PG19's
    /// pgstat_xact stack.
    pgstat_marks: Vec<
        std::collections::HashMap<String, crate::storage::PgXactRel, crate::fxhash::FxBuildHasher>,
    >,
}

impl Txn {
    /// v1.21: xid to stamp on new row versions — the innermost savepoint
    /// scope's sub-xid, or the top-level xid when no savepoint is active.
    /// Mirrors PG19's `GetCurrentTransactionId` (subtransactions get their
    /// own xids, which `heap_insert` stamps into xmin).
    fn write_xid(&self) -> u64 {
        self.sub_xids.last().copied().unwrap_or(self.xid)
    }

    /// v1.21: every xid owned by this transaction (top + all allocated
    /// sub-xids, including released ones), for visibility and undo.
    /// A released savepoint's rows stay visible to the transaction, and
    /// a ROLLBACK TO an outer savepoint must undo writes done under
    /// released inner savepoints.
    fn all_xids(&self) -> Vec<u64> {
        let mut v = Vec::with_capacity(self.owned_xids.len() + 1);
        v.push(self.xid);
        v.extend_from_slice(&self.owned_xids);
        v
    }
}

/// v0.66: snapshot of one stateful GUC's session value, for the
/// transaction GUC stack.
#[derive(Clone)]
enum SavedGuc {
    ReadOnly(Option<bool>),
    ByteaOutput(crate::storage::ByteaOutput),
    Toast(crate::storage::ToastCompression),
    /// v1.07: validated-but-unmodeled GUCs (planner knobs etc.): the
    /// pre-change entry of `session.gucs` (None = was at default).
    Generic(Option<String>),
    /// v1.95: `SET SESSION AUTHORIZATION`: pre-change session user
    /// and current role.
    SessionAuth {
        user: String,
        role: String,
    },
    /// v1.07: `SET TRANSACTION` characteristics: pre-change values of
    /// the current transaction's read-only flag, isolation level and
    /// deferrable flag. (PG19 routes SET TRANSACTION through the GUC
    /// stack: ROLLBACK TO SAVEPOINT reverts them.)
    TxnChars {
        read_only: Option<bool>,
        level: IsolationLevel,
        deferrable: Option<bool>,
    },
    /// v1.07: `default_transaction_isolation` session default.
    DefaultTxnLevel(Option<IsolationLevel>),
    /// v1.07: `default_transaction_deferrable` session default.
    DefaultTxnDeferrable(Option<bool>),
    /// v1.07: `SET ROLE`: the pre-change `session.role`.
    Role(String),
}

/// v0.66: one in-transaction GUC change.
struct GucStackEntry {
    /// GUC name (a string literal; only stateful GUCs push entries).
    name: &'static str,
    /// true = SET LOCAL (reverts at commit and abort);
    /// false = SET/RESET (persists at commit, reverts on abort).
    is_local: bool,
    /// Value in effect when this entry was pushed.
    saved: SavedGuc,
}

/// v0.66: read the current session value of a stateful GUC. None for
/// accepted no-op GUCs (no state to save or restore).
fn guc_saved_value(session: &Session, name: &str) -> Option<SavedGuc> {
    match name {
        "default_transaction_read_only" => Some(SavedGuc::ReadOnly(session.default_txn_read_only)),
        "bytea_output" => Some(SavedGuc::ByteaOutput(session.bytea_output)),
        "default_toast_compression" => Some(SavedGuc::Toast(session.default_toast_compression)),
        // v1.07: unmodeled GUCs live in `session.gucs`.
        _ if is_generic_guc(name) || is_custom_guc(name) => {
            Some(SavedGuc::Generic(session.gucs.get(name).cloned()))
        }
        "default_transaction_isolation" => {
            Some(SavedGuc::DefaultTxnLevel(session.default_txn_level))
        }
        "default_transaction_deferrable" => Some(SavedGuc::DefaultTxnDeferrable(
            session.default_txn_deferrable,
        )),
        "role" => Some(SavedGuc::Role(session.role.clone())),
        "session_authorization" => Some(SavedGuc::SessionAuth {
            user: session.session_user.clone(),
            role: session.role.clone(),
        }),
        _ => None,
    }
}

/// v0.66: write a saved GUC value back into the session.
fn restore_saved_guc(session: &mut Session, name: &str, saved: SavedGuc) {
    match (name, saved) {
        ("session_authorization", SavedGuc::SessionAuth { user, role }) => {
            session.session_user = user;
            session.role = role;
        }
        ("default_transaction_read_only", SavedGuc::ReadOnly(v)) => {
            session.default_txn_read_only = v;
        }
        ("bytea_output", SavedGuc::ByteaOutput(v)) => {
            session.bytea_output = v;
        }
        ("default_toast_compression", SavedGuc::Toast(v)) => {
            session.default_toast_compression = v;
        }
        // v1.07: unmodeled GUCs.
        (n, SavedGuc::Generic(v)) if is_generic_guc(n) || is_custom_guc(n) => match v {
            Some(s) => {
                session.gucs.insert(n.to_string(), s);
            }
            None => {
                session.gucs.remove(n);
            }
        },
        ("default_transaction_isolation", SavedGuc::DefaultTxnLevel(v)) => {
            session.default_txn_level = v;
        }
        ("default_transaction_deferrable", SavedGuc::DefaultTxnDeferrable(v)) => {
            session.default_txn_deferrable = v;
        }
        ("role", SavedGuc::Role(r)) => {
            session.role = r;
        }
        // v1.07: transaction characteristics revert only while the
        // transaction is still open (ROLLBACK TO SAVEPOINT); at
        // transaction end the Txn is gone and there is nothing to do.
        (
            _,
            SavedGuc::TxnChars {
                read_only,
                level,
                deferrable,
            },
        ) => {
            if let Some(t) = session.txn.as_mut() {
                t.read_only = read_only;
                t.level = level;
                t.deferrable = deferrable;
            }
        }
        _ => {}
    }
}

/// v0.66: record the pre-change value of a stateful GUC on the
/// transaction's GUC stack. No-op in autocommit (nothing to revert).
fn push_guc_entry(session: &mut Session, name: &'static str, is_local: bool) {
    let saved = match guc_saved_value(session, name) {
        Some(s) => s,
        None => return,
    };
    if let Some(t) = session.txn.as_mut() {
        t.guc_stack.push(GucStackEntry {
            name,
            is_local,
            saved,
        });
    }
}

/// v0.66: transaction end. On abort (`commit=false`) every stacked
/// change reverts (PG: SET/SET LOCAL effects disappear with a
/// rollback). On commit, only SET LOCAL entries revert; SET/RESET
/// persist for the session.
fn revert_guc_stack(session: &mut Session, stack: Vec<GucStackEntry>, commit: bool) {
    for e in stack.into_iter().rev() {
        if commit && !e.is_local {
            continue;
        }
        restore_saved_guc(session, e.name, e.saved);
    }
}

impl Session {
    /// v0.81: parsed-AST cache lookup. Returns the cached `Stmt` clone on
    /// a hit (epoch matches), or parses, caches, and returns on a miss.
    /// Failed parses are not cached. FIFO-evicted at `PARSE_CACHE_CAP`.
    pub(crate) fn cached_parse(
        &mut self,
        engine: &mut crate::storage::Engine,
        query: &str,
    ) -> Result<crate::sql::Stmt, crate::sql::SqlError> {
        let epoch = engine.catalog_epoch;
        match self.parse_cache.get(query) {
            Some(cached) if cached.epoch == epoch => {
                self.parse_cache_hits += 1;
                Ok(cached.stmt.clone())
            }
            _ => {
                self.parse_cache_misses += 1;
                let s = crate::sql::parse_statement(query)?;
                if !self.parse_cache.contains_key(query) {
                    if self.parse_cache.len() >= PARSE_CACHE_CAP {
                        if let Some(old) = self.parse_cache_order.pop_front() {
                            self.parse_cache.remove(&old);
                        }
                    }
                    self.parse_cache_order.push_back(query.to_string());
                }
                self.parse_cache.insert(
                    query.to_string(),
                    CachedParse {
                        epoch,
                        stmt: s.clone(),
                    },
                );
                Ok(s)
            }
        }
    }

    pub(crate) fn new(role: String) -> Self {
        Session {
            sid: NEXT_SID.fetch_add(1, Ordering::Relaxed),
            session_user: role.clone(),
            auth_user: role.clone(),
            role,
            // v1.07: no unmodeled GUCs set on a fresh session.
            gucs: HashMap::new(),
            stmts: HashMap::new(),
            portals: HashMap::new(),
            sql_prepared: HashMap::new(),
            in_error: false,
            txn: None,
            cursors: HashMap::new(),
            default_txn_level: None,
            default_txn_read_only: None,
            default_txn_deferrable: None,
            next_txn_level: None,
            next_txn_read_only: None,
            next_txn_deferrable: None,
            bytea_output: crate::storage::ByteaOutput::default(),
            default_toast_compression: crate::storage::ToastCompression::default(),
            // v1.00: no pending notices on a fresh session.
            pending_notices: Vec::new(),
            pending_warnings: Vec::new(),
            // v0.81: parsed-AST cache starts empty.
            parse_cache: HashMap::new(),
            parse_cache_order: std::collections::VecDeque::new(),
            parse_cache_hits: 0,
            parse_cache_misses: 0,
        }
    }
}

/// v0.16: an open SQL cursor. The DECLARE-time query result is
/// materialized (columns + rows + position); FETCH advances `pos`.
/// (Named `SqlCursor` — `protocol::Cursor` is the wire-protocol cursor.)
pub(crate) struct SqlCursor {
    /// v0.89: lazy query — `Some` until the first FETCH materializes
    /// it (PG19 defers query errors to FETCH, not DECLARE). `None`
    /// once materialized.
    query: Option<sql::SelectStmt>,
    cols: Vec<(String, ColType)>,
    rows: Vec<Row>,
    /// v2.47: per-row (table name, ctid offset) captured at
    /// materialization when the DECLARE query is a simply updatable
    /// scan of one plain table (PG19 CurrentOfExpr support); empty
    /// when the scan shape does not qualify. Parallel to `rows`.
    tids: Vec<Option<(String, u32)>>,
    /// v2.47: the cursor survived a COMMIT via WITH HOLD — PG19
    /// rejects WHERE CURRENT OF against it (24000).
    held: bool,
    /// v2.47: the WHERE CURRENT OF capture target of the DECLARE
    /// query — (qualifier, table) of the single plain-table scan, or
    /// of the single locked table when a locking clause names one —
    /// plus the resolved locked table names (with multiplicity) for
    /// PG19 execCurrent.c's FOR UPDATE/SHARE reference checks.
    current_of_target: Option<(String, String)>,
    lock_clause: bool,
    lock_refs: Vec<String>,
    /// Current row index: -1 = before the first row, rows.len() = after
    /// the last row (Postgres positions the cursor on the last row
    /// retrieved).
    pos: i64,
    with_hold: bool,
    /// v0.89: set when a FETCH raised an error — the portal is "dead
    /// to the world" (PG19); further FETCHes get `portal cannot be run`
    /// instead of re-executing.
    dead: bool,
}

/// v0.16: cursor state captured at SAVEPOINT time, kept in lockstep with
/// `Txn::savepoints`. On ROLLBACK TO, cursor positions rewind and cursors
/// created after the savepoint are closed — like Postgres.
struct CursorMark {
    // v0.89: fetch positions are NOT rewound by ROLLBACK TO (PG19
    // keeps them); only the cursor set is restored, closing cursors
    // declared after the savepoint.
    names: HashSet<String>,
}

/// v0.11: live connection counts per role, enforcing CONNECTION LIMIT.
/// Incremented after successful authentication, decremented when the
/// connection closes.
static SESSION_COUNTS: std::sync::OnceLock<Mutex<HashMap<String, usize>>> =
    std::sync::OnceLock::new();

/// v0.11: live connection counts per role (see SESSION_COUNTS).
/// v0.11: RAII guard for a CONNECTION LIMIT slot. Releasing the slot in
/// `Drop` frees it on *every* exit path — clean Terminate, client EOF,
/// read errors, and I/O failures between authentication and the session
/// loop alike — so a slot can never leak.
struct ConnSlot {
    role: String,
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        let mut counts = lock_counts();
        if let Some(n) = counts.get_mut(&self.role) {
            *n = n.saturating_sub(1);
        }
    }
}

fn session_counts() -> &'static Mutex<HashMap<String, usize>> {
    SESSION_COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// v0.12: poison-recovering lock helpers.
///
/// Every worker thread shares the global engine/wal mutexes, so a panic
/// in one statement poisons the mutex and — with a plain `.unwrap()` —
/// would wedge the whole server: every subsequent connection thread
/// would panic on lock and die. Recovering with `into_inner()` keeps the
/// server alive (per-statement undo paths make a mid-statement panic
/// leave consistent state in the common cases) and logs loudly so the
/// underlying bug is not silent. This is the pragmatic middle ground
/// between "wedge forever" and PostgreSQL's "restart the postmaster".
pub(crate) fn lock_engine(engine: &Arc<Mutex<Engine>>) -> std::sync::MutexGuard<'_, Engine> {
    match engine.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            eprintln!(
                "v0.12 WARNING: engine lock was poisoned by a panicking worker thread; \
                 recovering the lock so the server stays up"
            );
            poisoned.into_inner()
        }
    }
}

pub(crate) fn lock_wal(wal: &Arc<Mutex<Wal>>) -> std::sync::MutexGuard<'_, Wal> {
    match wal.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            eprintln!(
                "v0.12 WARNING: wal lock was poisoned by a panicking worker thread; \
                 recovering the lock so the server stays up"
            );
            poisoned.into_inner()
        }
    }
}

fn lock_counts() -> std::sync::MutexGuard<'static, HashMap<String, usize>> {
    match session_counts().lock() {
        Ok(g) => g,
        Err(poisoned) => {
            eprintln!("v0.12 WARNING: session-count lock was poisoned; recovering");
            poisoned.into_inner()
        }
    }
}

/// v0.11: authentication mode. `RUSTGRES_AUTH=scram-sha-256` (or `scram`)
/// requires SCRAM-SHA-256 password auth; anything else (including unset)
/// is trust auth, like PostgreSQL's `trust` pg_hba line.
#[derive(PartialEq)]
enum AuthMode {
    Trust,
    Scram,
}

fn auth_mode() -> AuthMode {
    match std::env::var("RUSTGRES_AUTH").as_deref() {
        Ok("scram-sha-256") | Ok("scram") => AuthMode::Scram,
        _ => AuthMode::Trust,
    }
}

/// v0.11: parse the startup packet's key/value parameters. `buf` is the
/// raw packet body including the leading protocol int32.
fn parse_startup_params(buf: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if buf.len() < 4 {
        return out;
    }
    let mut parts = buf[4..].split(|b| *b == 0);
    loop {
        let k = parts.next();
        let v = parts.next();
        match (k, v) {
            (Some(k), Some(v)) => {
                if k.is_empty() {
                    break;
                }
                out.push((
                    String::from_utf8_lossy(k).into_owned(),
                    String::from_utf8_lossy(v).into_owned(),
                ));
            }
            _ => break,
        }
    }
    out
}

pub fn handle_connection(stream: TcpStream, engine: Arc<Mutex<Engine>>, wal: Arc<Mutex<Wal>>) {
    // Reads use the raw socket; writes go through a BufWriter so each
    // message's small write_all calls (type byte, length, payload) — and,
    // crucially, thousands of DataRows — coalesce into a few large TCP
    // segments. Without this, TCP_NODELAY turns every row into its own
    // packet (see benches/BASELINE.md).
    let writer = BufWriter::new(stream.try_clone().expect("try_clone failed"));
    if let Err(e) = run_connection(stream, writer, engine, wal) {
        eprintln!("connection closed with error: {}", e);
    }
}

fn run_connection(
    mut reader: TcpStream,
    mut writer: Writer,
    engine: Arc<Mutex<Engine>>,
    wal: Arc<Mutex<Wal>>,
) -> io::Result<()> {
    // --- Startup handshake -------------------------------------------------
    let startup_params: Vec<(String, String)>;
    loop {
        let (proto, buf) = read_startup(&mut reader)?;
        if proto == SSL_REQUEST_CODE {
            // We don't do SSL; say so ('N') and wait for the real startup packet.
            writer.write_all(b"N")?;
            writer.flush()?;
            continue;
        }
        if proto == CANCEL_REQUEST_CODE {
            // No cancellation support: close quietly without an error log.
            return Ok(());
        }
        if proto != PROTOCOL_V3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported startup protocol {}", proto),
            ));
        }
        startup_params = parse_startup_params(&buf);
        break;
    }

    // v0.11: the startup packet's `user` selects the role (default
    // `postgres`, like PostgreSQL). Role names are case-folded.
    let user = startup_params
        .iter()
        .find(|(k, _)| k == "user")
        .map(|(_, v)| v.to_lowercase())
        .unwrap_or_else(|| "postgres".to_string());

    // v0.11: the startup packet's `database` selects the database. The
    // server hosts a single database ("postgres"); the name is honored in
    // authorization messages.
    let database = startup_params
        .iter()
        .find(|(k, _)| k == "database")
        .map(|(_, v)| v.to_lowercase())
        .unwrap_or_else(|| "postgres".to_string());

    // v0.11: authenticate (trust or SCRAM-SHA-256), then authorize
    // (CONNECT privilege + CONNECTION LIMIT). A `None` return means an
    // auth error was already sent; close the connection cleanly.
    let (role_name, _slot) =
        match authenticate(&mut reader, &mut writer, &engine, &user, &database)? {
            Some(pair) => pair,
            None => return Ok(()),
        };
    // `_slot` lives until the end of this function: its Drop releases the
    // CONNECTION LIMIT slot on every exit path, so no manual release is
    // needed (and none can be skipped by an early `?`).

    // ParameterStatus
    let params: &[(&str, &str)] = &[
        ("server_version", SERVER_VERSION),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("TimeZone", "UTC"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
    ];
    for (k, v) in params {
        MsgBuilder::new(b'S').cstr(k).cstr(v).send(&mut writer)?;
    }

    // BackendKeyData
    let pid = std::process::id() as i32;
    let secret = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as i32)
        .unwrap_or(0);
    MsgBuilder::new(b'K')
        .i32(pid)
        .i32(secret)
        .send(&mut writer)?;

    // ReadyForQuery (idle)
    let mut session = Session::new(role_name.clone());
    // v2.34: pg_stat_database.sessions counts this backend.
    {
        let mut guard = lock_engine(&engine);
        exec::record_session_start(&mut guard);
    }

    // v0.13: `replication=true` connections speak the walsender protocol
    // instead of SQL (ParameterStatus/BackendKeyData above are shared).
    if repl::is_replication_startup(&startup_params) {
        if !repl::check_replication_role(&engine, &role_name) {
            send_error(
                &mut writer,
                "42501",
                "permission denied: replication connections require a superuser role",
            )?;
            writer.flush()?;
            return Ok(());
        }
        send_ready(&mut writer, &session)?;
        writer.flush()?;
        return repl::run_replication(&mut reader, &mut writer, &engine, &wal, role_name, database);
    }

    send_ready(&mut writer, &session)?;
    writer.flush()?;

    let result = message_loop(&mut reader, &mut writer, &engine, &wal, &mut session);
    // Disconnect cleanup: an open transaction must not leak its uncommitted
    // versions or its xid (both would pin snapshots and vacuum forever).
    // Postgres aborts the transaction on disconnect; do the same on every
    // exit path — clean Terminate, client EOF, and read errors alike.
    if session.txn.is_some() {
        let _ = txn_rollback(&engine, &mut session, false);
    }
    // v0.22: session-local temp tables vanish on disconnect (PostgreSQL
    // semantics), along with their indexes.
    {
        let mut guard = lock_engine(&engine);
        guard.db.drop_session_temps(session.sid);
        // v2.34: pg_stat temp/per-backend state dies with the session.
        exec::pgstat_session_cleanup(&mut guard, session.sid);
    }
    result
}

/// v0.11: authenticate the startup-packet user. Returns the role name and
/// its connection-limit slot guard on success, or `None` after sending
/// an ErrorResponse (the connection is then closed cleanly, like
/// PostgreSQL). The guard must be held for the whole session so the
/// slot is released exactly once, on disconnect.
fn authenticate(
    reader: &mut TcpStream,
    writer: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    user: &str,
    database: &str,
) -> io::Result<Option<(String, ConnSlot)>> {
    // Snapshot the auth catalogs once for the whole exchange.
    let (snap, role) = {
        let guard = lock_engine(engine);
        let snap = guard.take_snapshot();
        let role = guard.db.find_role(user, &snap, 0).cloned();
        (snap, role)
    };
    match auth_mode() {
        AuthMode::Trust => {
            let r = match role {
                Some(r) => r,
                None => {
                    send_error(
                        writer,
                        "28P01",
                        &format!("role \"{}\" does not exist", user),
                    )?;
                    writer.flush()?;
                    return Ok(None);
                }
            };
            if !r.can_login {
                send_error(
                    writer,
                    "28000",
                    &format!("role \"{}\" is not permitted to log in", user),
                )?;
                writer.flush()?;
                return Ok(None);
            }
            // v0.11: authorize (CONNECT + CONNECTION LIMIT) before
            // AuthenticationOk, like PostgreSQL.
            let slot = finish_login(writer, engine, &r, &snap, database)?;
            if let Some(slot) = slot {
                MsgBuilder::new(b'R').i32(0).send(writer)?;
                Ok(Some((r.name.clone(), slot)))
            } else {
                Ok(None)
            }
        }
        AuthMode::Scram => scram_auth(reader, writer, engine, user, role, &snap, database),
    }
}

/// v0.11: post-authentication authorization shared by both auth modes:
/// the CONNECT privilege on the database, then the role's CONNECTION
/// LIMIT. On success the connection-limit slot is returned as a guard
/// that releases it when dropped.
fn finish_login(
    writer: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    role: &crate::storage::Role,
    snap: &crate::storage::Snapshot,
    database: &str,
) -> io::Result<Option<ConnSlot>> {
    {
        let guard = lock_engine(engine);
        if !crate::storage::db_connect_allowed(&guard.db, &role.name, snap, 0) {
            send_error(
                writer,
                "42501",
                &format!("permission denied for database \"{}\"", database),
            )?;
            writer.flush()?;
            return Ok(None);
        }
    }
    if role.connlimit >= 0 {
        let counts = lock_counts();
        let n = counts.get(&role.name).copied().unwrap_or(0);
        if n as i64 >= role.connlimit as i64 {
            send_error(
                writer,
                "53300",
                &format!("too many connections for role \"{}\"", role.name),
            )?;
            writer.flush()?;
            return Ok(None);
        }
    }
    // The guard's Drop releases the slot on every exit path.
    let mut counts = lock_counts();
    *counts.entry(role.name.clone()).or_insert(0) += 1;
    drop(counts);
    Ok(Some(ConnSlot {
        role: role.name.clone(),
    }))
}

/// v0.11: full SCRAM-SHA-256 exchange (RFC 7677, like PostgreSQL).
/// Unknown users get a dummy verifier so they are not enumerable by
/// timing; the "role does not exist" error is only sent after the
/// crypto verifies, exactly like PostgreSQL.
fn scram_auth(
    reader: &mut TcpStream,
    writer: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    user: &str,
    role: Option<crate::storage::Role>,
    snap: &crate::storage::Snapshot,
    database: &str,
) -> io::Result<Option<(String, ConnSlot)>> {
    // AuthenticationSASL, mechanisms = [SCRAM-SHA-256]. The list is a
    // sequence of C strings terminated by a single zero byte (like PG).
    MsgBuilder::new(b'R')
        .i32(10)
        .cstr("SCRAM-SHA-256")
        .u8(0)
        .send(writer)?;
    writer.flush()?;

    // SASLInitialResponse ('p'): mechanism name + initial client data.
    let msg = read_message(reader)?;
    if msg.typ != b'p' {
        send_error(writer, "08P01", "expected SASLInitialResponse")?;
        writer.flush()?;
        return Ok(None);
    }
    let mut cur = Cursor::new(&msg.payload);
    let mech = cur.read_cstring()?;
    if mech != "SCRAM-SHA-256" {
        send_error(
            writer,
            "08P01",
            &format!("unsupported SASL mechanism \"{}\"", mech),
        )?;
        writer.flush()?;
        return Ok(None);
    }
    let len = cur.read_i32()?;
    if len < 0 {
        send_error(writer, "08P01", "bad SASLInitialResponse length")?;
        writer.flush()?;
        return Ok(None);
    }
    let data = cur.read_bytes(len as usize)?;
    let client_first = String::from_utf8_lossy(&data).into_owned();

    let verifier = role
        .as_ref()
        .and_then(|r| r.password.clone())
        .unwrap_or_else(crate::crypto::dummy_verifier);
    let (exchange, server_first) =
        match crate::crypto::ScramExchange::begin(verifier, &client_first) {
            Ok(x) => x,
            Err(e) => {
                send_error(writer, "28P01", &e)?;
                writer.flush()?;
                return Ok(None);
            }
        };
    // AuthenticationSASLContinue.
    MsgBuilder::new(b'R')
        .i32(11)
        .bytes(server_first.as_bytes())
        .send(writer)?;
    writer.flush()?;

    // SASLResponse ('p'): client-final message.
    let msg = read_message(reader)?;
    if msg.typ != b'p' {
        send_error(writer, "08P01", "expected SASLResponse")?;
        writer.flush()?;
        return Ok(None);
    }
    let client_final = String::from_utf8_lossy(&msg.payload).into_owned();
    let server_final = match exchange.verify(&client_final) {
        Ok(s) => s,
        Err(_) => {
            // Wrong password or tampered messages: 28P01, like PG.
            send_error(writer, "28P01", "password authentication failed")?;
            writer.flush()?;
            return Ok(None);
        }
    };
    // Now that the crypto is done, resolve the role for real.
    let r = match role {
        Some(r) => r,
        None => {
            send_error(
                writer,
                "28P01",
                &format!("role \"{}\" does not exist", user),
            )?;
            writer.flush()?;
            return Ok(None);
        }
    };
    if r.password.is_none() {
        // SCRAM mode with no stored password can never succeed.
        send_error(writer, "28P01", "password authentication failed")?;
        writer.flush()?;
        return Ok(None);
    }
    if !r.can_login {
        send_error(
            writer,
            "28000",
            &format!("role \"{}\" is not permitted to log in", user),
        )?;
        writer.flush()?;
        return Ok(None);
    }
    // v0.11: VALID UNTIL enforcement (password expiry). Only checked for
    // password (SCRAM) authentication, like PostgreSQL; trust mode has no
    // password to expire.
    if crate::storage::password_expired(&r.valid_until) {
        send_error(
            writer,
            "28P01",
            &format!("password expired for role \"{}\"", user),
        )?;
        writer.flush()?;
        return Ok(None);
    }
    // AuthenticationSASLFinal, then (on successful authorization)
    // AuthenticationOk.
    MsgBuilder::new(b'R')
        .i32(12)
        .bytes(server_final.as_bytes())
        .send(writer)?;
    let slot = finish_login(writer, engine, &r, &snap, database)?;
    if let Some(slot) = slot {
        MsgBuilder::new(b'R').i32(0).send(writer)?;
        Ok(Some((r.name.clone(), slot)))
    } else {
        Ok(None)
    }
}

/// The per-message dispatch loop, extracted so `run_connection` can run
/// disconnect cleanup exactly once no matter how the loop exits.
fn message_loop(
    reader: &mut TcpStream,
    writer: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
) -> io::Result<()> {
    loop {
        let msg = read_message(reader)?;
        // After an extended-protocol error, discard everything until Sync.
        if session.in_error {
            match msg.typ {
                b'S' => {
                    send_ready(writer, session)?;
                    writer.flush()?;
                    session.in_error = false;
                }
                b'X' => break, // Terminate still terminates
                _ => {}
            }
            continue;
        }
        match msg.typ {
            b'Q' => {
                let mut cur = Cursor::new(&msg.payload);
                let sql_text = cur.read_cstring()?;
                handle_query(reader, writer, engine, wal, session, &sql_text)?;
            }
            b'P' => handle_parse(writer, engine, session, &msg.payload)?,
            b'B' => handle_bind(writer, engine, session, &msg.payload)?,
            b'D' => handle_describe(writer, engine, session, &msg.payload)?,
            b'E' => handle_execute(reader, writer, engine, wal, session, &msg.payload)?,
            b'C' => handle_close(writer, session, &msg.payload)?,
            b'X' => break, // Terminate
            b'H' => {
                writer.flush()?;
            }
            b'S' => {
                // Sync: ReadyForQuery with the real transaction status.
                send_ready(writer, session)?;
                writer.flush()?;
            }
            other => {
                // v0.12: PostgreSQL treats an unknown frontend message type
                // as FATAL (ERRCODE_PROTOCOL_VIOLATION): send the error and
                // close the connection rather than soldiering on.
                send_error(
                    writer,
                    "08P01",
                    &format!("invalid frontend message type '{}'", other as char),
                )?;
                writer.flush()?;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "protocol violation: unknown message type '{}'",
                        other as char
                    ),
                ));
            }
        }
        // Bulk responses (e.g. 10k DataRows) accumulate in the BufWriter
        // above; a single flush per message keeps the wire moving without
        // a syscall per row — and without it the client would hang waiting
        // for bytes we haven't pushed yet.
        writer.flush()?;
    }
    Ok(())
}

/// ReadyForQuery transaction status byte: 'I' idle, 'T' in transaction,
/// 'E' in a failed (aborted) transaction.
fn txn_status(session: &Session) -> u8 {
    match &session.txn {
        None => b'I',
        Some(t) if t.failed => b'E',
        Some(_) => b'T',
    }
}

pub(crate) fn send_ready(stream: &mut Writer, session: &Session) -> io::Result<()> {
    MsgBuilder::new(b'Z').u8(txn_status(session)).send(stream)
}

pub(crate) fn send_error(stream: &mut Writer, code: &str, message: &str) -> io::Result<()> {
    send_error_detail(stream, code, message, None)
}

/// v1.00: send a NoticeResponse ('N') for a `RAISE NOTICE` message.
/// Severity is NOTICE, code is 00000 (like PG's successful-completion
/// notices from plpgsql RAISE).
pub(crate) fn send_notice(stream: &mut Writer, message: &str) -> io::Result<()> {
    let mut b = MsgBuilder::new(b'N');
    b.u8(b'S')
        .cstr("NOTICE")
        .u8(b'V')
        .cstr("NOTICE")
        .u8(b'C')
        .cstr("00000")
        .u8(b'M')
        .cstr(message);
    b.send(stream)
}

/// v1.04: send a NoticeResponse ('N') with WARNING severity and SQLSTATE
/// 01000, like PG19's warnings (e.g. COMMIT/ROLLBACK with no transaction
/// in progress inside a multi-statement simple Query).
pub(crate) fn send_warning(stream: &mut Writer, message: &str) -> io::Result<()> {
    let mut b = MsgBuilder::new(b'N');
    b.u8(b'S')
        .cstr("WARNING")
        .u8(b'V')
        .cstr("WARNING")
        .u8(b'C')
        .cstr("01000")
        .u8(b'M')
        .cstr(message);
    b.send(stream)
}

/// v1.00: drain `session.pending_notices`, sending each as a
/// NoticeResponse. Called before the CommandComplete of a successful
/// statement (PG sends notices before the completion tag).
/// v1.04: warnings queued by `queue_warning` go first, with WARNING
/// severity (a statement never produces both at once).
/// v1.81: PG19 `client_min_messages` filtering — messages below the
/// configured level are not sent to the client (default `notice`, so
/// default behavior is unchanged).
fn drain_notices(stream: &mut Writer, session: &mut Session) -> io::Result<()> {
    let min_level = message_level_rank(
        &session
            .gucs
            .get("client_min_messages")
            .cloned()
            .unwrap_or_else(|| "notice".to_string()),
    );
    for warning in std::mem::take(&mut session.pending_warnings) {
        if message_level_rank("warning") >= min_level {
            send_warning(stream, &warning)?;
        }
    }
    for notice in std::mem::take(&mut session.pending_notices) {
        if message_level_rank("notice") >= min_level {
            send_notice(stream, &notice)?;
        }
    }
    Ok(())
}

/// v1.04: queue a WARNING-severity notice for the client (drained before
/// the next CommandComplete). Used for PG19's "there is no transaction
/// in progress" warning on COMMIT/ROLLBACK inside the implicit
/// transaction block of a multi-statement simple Query.
fn queue_warning(session: &mut Session, message: &str) {
    session.pending_warnings.push(message.to_string());
}

/// v0.71: ErrorResponse with an optional PG-style DETAIL (`D`) field.
/// v2.33: also carries an optional HINT (`H`) field.
pub(crate) fn send_error_detail(
    stream: &mut Writer,
    code: &str,
    message: &str,
    detail: Option<&str>,
) -> io::Result<()> {
    send_error_full(stream, code, message, detail, None)
}

pub(crate) fn send_error_full(
    stream: &mut Writer,
    code: &str,
    message: &str,
    detail: Option<&str>,
    hint: Option<&str>,
) -> io::Result<()> {
    let mut b = MsgBuilder::new(b'E');
    b.u8(b'S')
        .cstr("ERROR")
        .u8(b'V')
        .cstr("ERROR")
        .u8(b'C')
        .cstr(code)
        .u8(b'M')
        .cstr(message);
    if let Some(d) = detail {
        b.u8(b'D').cstr(d);
    }
    if let Some(h) = hint {
        b.u8(b'H').cstr(h);
    }
    b.u8(0);
    b.send(stream)
}

/// v0.71: send an `ExecError`, including its DETAIL line when present.
pub(crate) fn send_exec_error(stream: &mut Writer, e: &exec::ExecError) -> io::Result<()> {
    send_error_full(
        stream,
        e.code,
        &e.message,
        e.detail.as_deref(),
        e.hint.as_deref(),
    )
}

/// Extended-protocol failure: ErrorResponse, then discard input until Sync.
/// Like Postgres, a mid-transaction error aborts the transaction too.
fn protocol_error(
    stream: &mut Writer,
    session: &mut Session,
    code: &str,
    message: &str,
) -> io::Result<()> {
    send_error(stream, code, message)?;
    stream.flush()?;
    if let Some(t) = session.txn.as_mut() {
        t.failed = true;
    }
    session.in_error = true;
    Ok(())
}

/// Parse an extended-protocol message payload with `parse`; a structural
/// failure (payload shorter than its counts claim, unterminated cstring)
/// becomes a PG-style 08P01 protocol-violation ErrorResponse with the
/// connection surviving — PostgreSQL's `pq_getmsgint` raises
/// ERRCODE_PROTOCOL_VIOLATION the same way instead of dropping the
/// connection. Returns `Ok(None)` after sending the error.
fn parse_msg<T>(
    stream: &mut Writer,
    session: &mut Session,
    payload: &[u8],
    parse: impl FnOnce(&mut Cursor) -> Result<T, (String, String)>,
) -> io::Result<Option<T>> {
    let mut cur = Cursor::new(payload);
    match parse(&mut cur) {
        Ok(v) => Ok(Some(v)),
        Err((code, msg)) => {
            protocol_error(stream, session, &code, &msg)?;
            Ok(None)
        }
    }
}

// ---------------------------------------------------------------------------
// Simple query protocol (v0.1 behavior + v0.5 MVCC transactions)
// ---------------------------------------------------------------------------

/// Run one simple-protocol Query message. The message may hold several
/// `;`-separated statements. v1.04: like Postgres, a Query carrying more
/// than one statement runs its commands in a single implicit transaction
/// block (committed when the Query string is exhausted) when the session
/// has no explicit transaction open; a lone statement keeps the old
/// statement-atomic behavior. On the first error the remaining statements
/// are skipped and the implicit block is aborted, like Postgres. Exactly
/// one ReadyForQuery closes the message.
fn handle_query(
    reader: &mut TcpStream,
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    sql_text: &str,
) -> io::Result<()> {
    if sql_text.trim().is_empty() {
        MsgBuilder::new(b'I').send(stream)?; // EmptyQueryResponse
        send_ready(stream, session)?;
        stream.flush()?;
        return Ok(());
    }

    let statements = sql::split_statements(sql_text);
    // v1.04: PG19 implicit transaction block (see Txn::implicit).
    let implicit = statements.len() > 1 && session.txn.is_none();
    if implicit {
        begin_implicit_txn(engine, session);
    }
    let last_idx = statements.len().saturating_sub(1);
    for (idx, one) in statements.iter().enumerate() {
        let stmt = match sql::parse_statement(one) {
            Err(e) => {
                let msg = if e.code == "42601" {
                    format!("syntax error: {}", e.message)
                } else {
                    e.message.clone()
                };
                send_error(stream, e.code, &msg)?;
                // v0.77: PG aborts the transaction on ANY error —
                // including a simple-protocol parse error. In the
                // implicit block that means aborting the whole block.
                if session.txn.as_ref().is_some_and(|t| t.implicit) {
                    abort_implicit_txn(engine, session);
                } else if let Some(t) = session.txn.as_mut() {
                    t.failed = true;
                }
                break;
            }
            Ok(s) => s,
        };
        // The simple protocol has no parameters: a `$N` here is 42P02.
        let mut stmt = stmt;
        if let Err(e) = exec::subst_params(&mut stmt, &[]) {
            send_exec_error(stream, &e)?;
            // v0.77: same abort rule for the parameter-substitution
            // error as for parse errors above.
            if session.txn.as_ref().is_some_and(|t| t.implicit) {
                abort_implicit_txn(engine, session);
            } else if let Some(t) = session.txn.as_mut() {
                t.failed = true;
            }
            break;
        }
        // v0.10: COPY needs the protocol stream (CopyIn/CopyOut exchange).
        if let Stmt::Copy {
            table,
            columns,
            to_stdout,
            options,
            query,
        } = &stmt
        {
            // v0.17: READ ONLY enforcement — COPY FROM is a write.
            // (COPY TO is a read and stays allowed.)
            if !to_stdout && effective_read_only(session) {
                send_error(
                    stream,
                    "25006",
                    "cannot execute COPY in a read-only transaction",
                )?;
                break;
            }
            install_statement_context(session);
            let copy_ok = if *to_stdout {
                handle_copy_to(stream, engine, wal, session, table, columns, options, query)
            } else {
                handle_copy_from(
                    reader, stream, engine, wal, session, table, columns, options,
                )
            };
            if let Err(e) = copy_ok {
                // I/O errors abort the connection; SQL errors were already
                // reported as ErrorResponse inside the handler.
                if e.kind() != io::ErrorKind::InvalidData {
                    return Err(e);
                }
                // v1.04: a COPY statement error aborts the implicit block
                // too (like any other statement error).
                if session.txn.as_ref().is_some_and(|t| t.implicit) {
                    abort_implicit_txn(engine, session);
                    break;
                }
            }
            continue;
        }
        match run_statement(engine, wal, session, &stmt) {
            Err(e) => {
                send_exec_error(stream, &e)?;
                // v1.04: a statement error aborts PG19's implicit block
                // (the whole Query is one transaction); an explicit
                // transaction was already marked failed by run_statement.
                if session.txn.as_ref().is_some_and(|t| t.implicit) {
                    abort_implicit_txn(engine, session);
                }
                break;
            }
            Ok(ExecResult::Select { columns, rows }) => {
                send_row_description(stream, &columns)?;
                let mut row_buf = Vec::new();
                for row in &rows {
                    send_data_row_buf(stream, row, &mut row_buf, session.bytea_output)?;
                }
                // v1.00: notices before the completion tag.
                drain_notices(stream, session)?;
                MsgBuilder::new(b'C')
                    .cstr(&format!("SELECT {}", rows.len()))
                    .send(stream)?;
            }
            Ok(ExecResult::Explain { columns, rows }) => {
                send_row_description(stream, &columns)?;
                let mut row_buf = Vec::new();
                for row in &rows {
                    send_data_row_buf(stream, row, &mut row_buf, session.bytea_output)?;
                }
                drain_notices(stream, session)?;
                MsgBuilder::new(b'C').cstr("EXPLAIN").send(stream)?;
            }
            Ok(ExecResult::Command { tag }) => {
                drain_notices(stream, session)?;
                MsgBuilder::new(b'C').cstr(&tag).send(stream)?;
            }
            // v0.10: DML with RETURNING sends rows like a SELECT, then the
            // completion tag; without RETURNING it is just the tag.
            // (RowDescription is sent even for zero rows, like Postgres.)
            Ok(ExecResult::Dml { tag, columns, rows }) => {
                if !columns.is_empty() {
                    send_row_description(stream, &columns)?;
                    let mut row_buf = Vec::new();
                    for row in &rows {
                        send_data_row_buf(stream, row, &mut row_buf, session.bytea_output)?;
                    }
                }
                drain_notices(stream, session)?;
                MsgBuilder::new(b'C').cstr(&tag).send(stream)?;
            }
        }
        // v1.04: COMMIT/ROLLBACK inside the implicit block ends it (with
        // a warning); the rest of the Query string runs in a fresh one.
        if implicit && idx != last_idx && session.txn.is_none() {
            begin_implicit_txn(engine, session);
        }
    }

    // v1.04: a Query string that never saw BEGIN leaves no transaction
    // behind — commit the surviving implicit block, like Postgres (an
    // explicit transaction, which BEGIN converted the implicit block
    // into, stays open past the Query).
    if implicit && session.txn.as_ref().is_some_and(|t| t.implicit) {
        if let Err(e) = commit_implicit_txn(engine, wal, session) {
            send_exec_error(stream, &e)?;
        }
    }

    send_ready(stream, session)?;
    stream.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// v0.10: COPY protocol
// ---------------------------------------------------------------------------

/// v0.17: outcome of reading the COPY FROM data stream.
enum CopyFromRead {
    /// CopyDone received — the raw accumulated bytes.
    Done(Vec<u8>),
    /// CopyFail or an unexpected message — (SQLSTATE, message) for the
    /// caller to report through its protocol path.
    SqlError(String, String),
}

/// v0.17: read CopyData until CopyDone / CopyFail — shared by the simple
/// and extended protocol COPY FROM paths. A client Terminate ('X') or a
/// transport failure is an io error (abort the connection); anything else
/// unexpected becomes an 08P01 SQL error for the caller to report.
fn copy_from_read(reader: &mut TcpStream) -> io::Result<CopyFromRead> {
    let mut data = Vec::new();
    loop {
        let msg = read_message(reader)?;
        match msg.typ {
            b'd' => {
                data.extend_from_slice(&msg.payload);
            }
            b'c' => return Ok(CopyFromRead::Done(data)), // CopyDone
            b'f' => {
                // CopyFail: the client reports why.
                let reason = String::from_utf8_lossy(&msg.payload);
                return Ok(CopyFromRead::SqlError(
                    "57000".to_string(),
                    format!("COPY failed: {}", reason),
                ));
            }
            b'X' => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "client terminated during COPY",
                ));
            }
            _ => {
                return Ok(CopyFromRead::SqlError(
                    "08P01".to_string(),
                    format!(
                        "unexpected message '{}' during COPY FROM STDIN",
                        msg.typ as char
                    ),
                ));
            }
        }
    }
}

/// v0.17: COPY TO data fetch — shared by the simple and extended
/// protocol paths. Runs under the session's transaction context
/// (aborted txn -> 25P02; data errors mark the txn failed, like
/// run_statement). Returns ExecError for the caller to report through
/// its own protocol path.
fn copy_to_fetch(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    table: &str,
    columns: &Option<Vec<String>>,
    query: &Option<Box<sql::SelectStmt>>,
) -> Result<(Vec<(String, ColType)>, Vec<Row>), exec::ExecError> {
    if let Some(t) = &session.txn {
        if t.failed {
            return Err(exec::ExecError {
                detail: None,
                hint: None,
                code: "25P02",
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .to_string(),
            });
        }
    }
    let mut guard = lock_engine(engine);
    if session.txn.is_some() {
        let t = session.txn.as_mut().unwrap();
        let (snap, xid, level) = stmt_snapshot(&mut guard, Some(&mut *t));
        let write_xid = t.write_xid();
        eprintln!(
            "DEBUG txn_execute write_xid={} all_xids={:?}",
            write_xid,
            t.all_xids()
        );
        let mut ctx = StmtCtx {
            privs_suppressed: false,
            snap: &snap,
            own: xid,
            write_xid,
            all_xids: t.all_xids(),
            level,
            session: session.sid,
            role: &session.role,
            read_only: t.read_only == Some(true),
            writes: &mut t.writes,
            default_toast_compression: session.default_toast_compression,
            notices: Vec::new(),
        };
        match match query {
            Some(q) => exec::copy_query_rows(&mut *guard, &mut ctx, q),
            None => exec::copy_to_rows(&mut *guard, &mut ctx, table, columns),
        } {
            Ok(r) => Ok(r),
            Err(e) => {
                t.failed = true;
                Err(e)
            }
        }
    } else {
        let xid = guard.begin_txn();
        let snap = guard.take_snapshot();
        let mut writes: Vec<WriteOp> = Vec::new();
        let result = {
            let mut ctx = StmtCtx {
                privs_suppressed: false,
                snap: &snap,
                own: xid,
                write_xid: xid,
                all_xids: vec![xid],
                level: IsolationLevel::ReadCommitted,
                session: session.sid,
                role: &session.role,
                read_only: session.default_txn_read_only == Some(true),
                default_toast_compression: session.default_toast_compression,
                notices: Vec::new(),
                writes: &mut writes,
            };
            match query {
                Some(q) => exec::copy_query_rows(&mut *guard, &mut ctx, q),
                None => exec::copy_to_rows(&mut *guard, &mut ctx, table, columns),
            }
        };
        // COPY TO is read-only; retire the xid.
        retire_txn(&mut guard, xid);
        result
    }
}

/// v0.17: send CopyOutResponse + CopyData (header + rows) + CopyDone —
/// shared by the simple and extended protocol COPY TO paths.
/// v2.37: JSON-escape a string for COPY FORMAT JSON output (PG19
/// copyto.c uses the standard JSON string rules).
fn json_escape_into(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            '\u{08}' => out.extend_from_slice(b"\\b"),
            '\u{0c}' => out.extend_from_slice(b"\\f"),
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes());
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// v2.37: one COPY FORMAT JSON row: `{"name":value,...}` with PG19
/// value typing (numbers and booleans bare, null bare, JSON values
/// embedded, everything else a quoted string of its text form).
fn copy_json_row(cols: &[(String, ColType)], row: &Row, out: &mut Vec<u8>) {
    out.push(b'{');
    for (i, ((name, ty), v)) in cols.iter().zip(row.iter()).enumerate() {
        if i > 0 {
            out.push(b',');
        }
        json_escape_into(name, out);
        out.push(b':');
        match v {
            Value::Null => out.extend_from_slice(b"null"),
            Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
            Value::SmallInt(n) => out.extend_from_slice(n.to_string().as_bytes()),
            Value::Int(n) => out.extend_from_slice(n.to_string().as_bytes()),
            Value::BigInt(n) => out.extend_from_slice(n.to_string().as_bytes()),
            Value::Float4(f) => out.extend_from_slice(f.to_string().as_bytes()),
            Value::Float(f) => out.extend_from_slice(f.to_string().as_bytes()),
            Value::Numeric(_) => {
                let text = v.to_text().unwrap_or_default();
                out.extend_from_slice(text.as_bytes());
            }
            other => {
                let text = other.to_text().unwrap_or_default();
                // JSON/JSONB column values embed verbatim; everything
                // else is a quoted string of its text form.
                if matches!(ty, ColType::Json | ColType::Jsonb) {
                    out.extend_from_slice(text.as_bytes());
                } else {
                    json_escape_into(&text, out);
                }
            }
        }
    }
    out.push(b'}');
}

/// v2.37: resolve FORCE_QUOTE column names to positions in the
/// COPY output column list (unknown names were already validated by
/// the fetch path's column checks; unmatched names simply never
/// quote).
fn with_force_quote_pos(options: &CopyOptions, cols: &[(String, ColType)]) -> CopyOptions {
    let mut o = options.clone();
    if !o.force_quote.is_empty() {
        o.force_quote_pos = cols
            .iter()
            .map(|(n, _)| o.force_quote.iter().any(|f| f == n))
            .collect();
    }
    o
}

fn send_copy_out(
    stream: &mut Writer,
    cols: &[(String, ColType)],
    rows: &[Row],
    options: &CopyOptions,
) -> io::Result<()> {
    // CopyOutResponse: format (0=text, 1=csv), column count, per-column
    // format codes (all text=0).
    let fmt: i8 = match options.format {
        CopyFormat::Text => 0,
        CopyFormat::Csv => 1,
        CopyFormat::Json => 0,
    };
    let mut b = MsgBuilder::new(b'H');
    b.u8(fmt as u8).i16(cols.len() as i16);
    for _ in cols {
        b.i16(0);
    }
    b.send(stream)?;
    if options.format == CopyFormat::Json {
        // v2.37: one JSON object per row, one CopyData per line;
        // FORCE_ARRAY wraps the stream in [ ... ] with PG19's exact
        // layout (first row prefixed by a space, later rows by a
        // comma, brackets on their own lines).
        let mut data = Vec::new();
        if options.force_array {
            MsgBuilder::new(b'd').bytes(b"[\n").send(stream)?;
        }
        for (i, row) in rows.iter().enumerate() {
            data.clear();
            if options.force_array {
                data.push(if i == 0 { b' ' } else { b',' });
            }
            copy_json_row(cols, row, &mut data);
            data.push(b'\n');
            MsgBuilder::new(b'd').bytes(&data).send(stream)?;
        }
        if options.force_array {
            MsgBuilder::new(b'd').bytes(b"]\n").send(stream)?;
        }
        MsgBuilder::new(b'c').send(stream)?; // CopyDone
        return Ok(());
    }
    // Header row (column names) when requested.
    if options.header_lines > 0 {
        let mut data = Vec::new();
        let names: Vec<String> = cols.iter().map(|(n, _)| n.clone()).collect();
        let nulls = vec![false; names.len()];
        copy::format_row(&names, &nulls, &mut data, options);
        MsgBuilder::new(b'd').bytes(&data).send(stream)?;
    }
    // Data rows.
    let mut data = Vec::new();
    for row in rows {
        data.clear();
        let mut fields = Vec::with_capacity(row.len());
        let mut nulls = Vec::with_capacity(row.len());
        for v in row.iter() {
            match v.to_text() {
                None => {
                    fields.push(String::new());
                    nulls.push(true);
                }
                Some(s) => {
                    fields.push(s);
                    nulls.push(false);
                }
            }
        }
        copy::format_row(&fields, &nulls, &mut data, options);
        MsgBuilder::new(b'd').bytes(&data).send(stream)?;
    }
    MsgBuilder::new(b'c').send(stream)?; // CopyDone
    Ok(())
}

/// v0.17: resolve the COPY FROM column count (validates table/columns) —
/// shared by the simple and extended protocol paths.
fn copy_from_ncols(
    engine: &Arc<Mutex<Engine>>,
    session: u64,
    table: &str,
    columns: &Option<Vec<String>>,
) -> Result<usize, exec::ExecError> {
    let mut guard = lock_engine(engine);
    let snap = guard.take_snapshot();
    // Use a throwaway xid for the snapshot owner (read-only).
    let xid = guard.begin_txn();
    let r = exec::copy_ncols(&*guard, &snap, xid, session, table, columns);
    retire_txn(&mut guard, xid);
    r
}

/// v0.17: parse COPY FROM bytes and insert — shared by the simple and
/// extended protocol paths. A parse error rolls back the transaction
/// (if any), like the v0.10 simple-protocol behavior; an insert error
/// marks it failed. Returns the inserted row count.
fn copy_from_ingest(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    table: &str,
    columns: &Option<Vec<String>>,
    options: &CopyOptions,
    ncols: usize,
    data: &[u8],
) -> Result<u64, exec::ExecError> {
    // v2.37: resolve FORCE_NOT_NULL / FORCE_NULL column names to
    // positions in the effective COPY column list (PG19 copyfrom.c:
    // a named column outside the list is 42P10). The effective list
    // is the explicit column list or the table's columns in order.
    // v2.37: HEADER MATCH (PG19 copyfromparse.c): the first line's
    // fields must equal the effective COPY column names, else
    // 22P04. Verified here (names + raw line available); the line
    // is stripped and the header skip disabled for the row parse.
    let data_owned;
    let data = if options.header_lines == -1 {
        let names: Vec<String> = match columns {
            Some(cols) => cols.clone(),
            None => {
                let mut guard = lock_engine(engine);
                let snap = guard.take_snapshot();
                let xid = guard.begin_txn();
                let r = exec::copy_column_names(&*guard, &snap, xid, session.sid, table, columns);
                retire_txn(&mut guard, xid);
                r?
            }
        };
        let nl = data
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(data.len());
        let mut line = &data[..nl];
        if line.ends_with(b"\n") {
            line = &line[..line.len() - 1];
        }
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        let bad = |message: String| exec::ExecError {
            detail: None,
            hint: None,
            code: "22P04",
            message,
        };
        let fields: Vec<Option<String>> = match options.format {
            CopyFormat::Csv => {
                // Minimal CSV split of the single header line.
                let mut out: Vec<Option<String>> = Vec::new();
                let mut cur = Vec::new();
                let mut quoted = false;
                let mut in_q = false;
                let mut i = 0;
                while i < line.len() {
                    let b = line[i];
                    if in_q {
                        if b == options.quote {
                            if i + 1 < line.len() && line[i + 1] == options.quote {
                                cur.push(b);
                                i += 2;
                            } else {
                                in_q = false;
                                i += 1;
                            }
                        } else {
                            cur.push(b);
                            i += 1;
                        }
                    } else if b == options.quote && cur.is_empty() {
                        quoted = true;
                        in_q = true;
                        i += 1;
                    } else if b == options.delimiter {
                        let text = String::from_utf8_lossy(&cur).into_owned();
                        out.push(if !quoted && text == options.null {
                            None
                        } else {
                            Some(text)
                        });
                        cur = Vec::new();
                        quoted = false;
                        i += 1;
                    } else {
                        cur.push(b);
                        i += 1;
                    }
                }
                let text = String::from_utf8_lossy(&cur).into_owned();
                out.push(if !quoted && text == options.null {
                    None
                } else {
                    Some(text)
                });
                out
            }
            _ => line
                .split(|&b| b == options.delimiter)
                .map(|f| {
                    let text = String::from_utf8_lossy(f).into_owned();
                    if text == options.null {
                        None
                    } else {
                        Some(text)
                    }
                })
                .collect(),
        };
        if fields.len() != names.len() {
            return Err(bad(format!(
                "wrong number of fields in header line: got {}, expected {}",
                fields.len(),
                names.len()
            )));
        }
        for (i, (f, name)) in fields.iter().zip(names.iter()).enumerate() {
            match f {
                None => {
                    return Err(bad(format!(
                        "column name mismatch in header line field {}: got null value (\"{}\"), expected \"{}\"",
                        i + 1,
                        options.null,
                        name
                    )));
                }
                Some(v) if v != name => {
                    return Err(bad(format!(
                        "column name mismatch in header line field {}: got \"{}\", expected \"{}\"",
                        i + 1,
                        v,
                        name
                    )));
                }
                _ => {}
            }
        }
        data_owned = data[nl..].to_vec();
        &data_owned[..]
    } else {
        data
    };
    let mut options_owned;
    let options = if !options.force_not_null.is_empty()
        || !options.force_null.is_empty()
        || options.header_lines == -1
    {
        let names: Vec<String> = match columns {
            Some(cols) => cols.clone(),
            None => {
                let mut guard = lock_engine(engine);
                let snap = guard.take_snapshot();
                let xid = guard.begin_txn();
                let r = exec::copy_column_names(&*guard, &snap, xid, session.sid, table, columns);
                retire_txn(&mut guard, xid);
                r?
            }
        };
        let resolve = |list: &[String], what: &str| -> Result<Vec<bool>, exec::ExecError> {
            let mut pos = vec![false; names.len()];
            for n in list {
                match names.iter().position(|c| c == n) {
                    Some(i) => pos[i] = true,
                    None => {
                        return Err(exec::ExecError {
                            detail: None,
                            hint: None,
                            code: "42P10",
                            message: format!("{} column \"{}\" not referenced by COPY", what, n),
                        });
                    }
                }
            }
            Ok(pos)
        };
        options_owned = options.clone();
        if options_owned.header_lines == -1 {
            // The MATCH line was verified and stripped above.
            options_owned.header_lines = 0;
        }
        options_owned.force_not_null_pos = resolve(&options.force_not_null, "FORCE_NOT_NULL")?;
        options_owned.force_null_pos = resolve(&options.force_null, "FORCE_NULL")?;
        &options_owned
    } else {
        options
    };
    // Parse (line-numbered errors).
    let parsed = match copy::parse_rows(data, options, ncols) {
        Ok(r) => r,
        Err(e) => {
            // The failed COPY aborts the transaction (like Postgres).
            if session.txn.is_some() {
                let _ = txn_rollback(engine, session, false);
            }
            return Err(exec::ExecError {
                detail: None,
                hint: None,
                code: "22P04",
                message: format!("COPY error on line {}: {}", e.line, e.message),
            });
        }
    };
    // Insert (transactional: uses the session txn if any, else autocommit).
    if session.txn.is_some() {
        let mut guard = lock_engine(engine);
        let t = session.txn.as_mut().unwrap();
        let (snap, xid, level) = stmt_snapshot(&mut guard, Some(&mut *t));
        let r = {
            let write_xid = t.write_xid();
            let mut ctx = StmtCtx {
                privs_suppressed: false,
                snap: &snap,
                own: xid,
                write_xid,
                all_xids: t.all_xids(),
                level,
                session: session.sid,
                role: &session.role,
                read_only: t.read_only == Some(true),
                default_toast_compression: session.default_toast_compression,
                notices: Vec::new(),
                writes: &mut t.writes,
            };
            exec::copy_from_rows(&mut *guard, &mut ctx, table, columns, parsed)
        };
        if r.is_err() {
            t.failed = true;
        }
        r
    } else {
        let mut guard = lock_engine(engine);
        let xid = guard.begin_txn();
        let snap = guard.take_snapshot();
        let mut writes: Vec<WriteOp> = Vec::new();
        let r = {
            let mut ctx = StmtCtx {
                privs_suppressed: false,
                snap: &snap,
                own: xid,
                write_xid: xid,
                all_xids: vec![xid],
                level: IsolationLevel::ReadCommitted,
                session: session.sid,
                role: &session.role,
                read_only: session.default_txn_read_only == Some(true),
                default_toast_compression: session.default_toast_compression,
                notices: Vec::new(),
                writes: &mut writes,
            };
            exec::copy_from_rows(&mut *guard, &mut ctx, table, columns, parsed)
        };
        // Mirror autocommit_execute: undo+retire on failure; WAL+retire on
        // success.
        match r {
            Ok(n) => {
                // v2.06: COPY is a whole autocommit transaction —
                // fire deferred FK checks before the WAL commit.
                {
                    let mut ctx = StmtCtx {
                        privs_suppressed: false,
                        snap: &snap,
                        own: xid,
                        write_xid: xid,
                        all_xids: vec![xid],
                        level: IsolationLevel::ReadCommitted,
                        session: session.sid,
                        role: &session.role,
                        read_only: session.default_txn_read_only == Some(true),
                        default_toast_compression: session.default_toast_compression,
                        notices: Vec::new(),
                        writes: &mut writes,
                    };
                    if let Err(e) = exec::flush_deferred_fk(&mut guard, &mut ctx, None) {
                        drop(ctx);
                        undo_all(&mut guard, &[xid], &writes);
                        exec::pgstat_abort(&mut guard, session.sid, xid);
                        exec::deferred_clear(&mut guard, session.sid);
                        retire_txn(&mut guard, xid);
                        auto_vacuum(&mut guard, &writes);
                        return Err(e);
                    }
                }
                exec::deferred_clear(&mut guard, session.sid);
                let records =
                    match wal::records_for_commit(&guard, xid, &writes, session.sid, &[xid]) {
                        Ok(r) => r,
                        Err(msg) => {
                            undo_all(&mut guard, &[xid], &writes);
                            exec::pgstat_abort(&mut guard, session.sid, xid);
                            retire_txn(&mut guard, xid);
                            auto_vacuum(&mut guard, &writes);
                            return Err(exec::ExecError {
                                detail: None,
                                hint: None,
                                code: "40001",
                                message: format!(
                                    "could not serialize access due to concurrent update: {}",
                                    msg
                                ),
                            });
                        }
                    };
                if let Err(e) = lock_wal(wal).append_batch(&records) {
                    undo_all(&mut guard, &[xid], &writes);
                    exec::pgstat_abort(&mut guard, session.sid, xid);
                    retire_txn(&mut guard, xid);
                    auto_vacuum(&mut guard, &writes);
                    return Err(exec::ExecError {
                        detail: None,
                        hint: None,
                        code: "58000",
                        message: format!("WAL write failed: {}", e),
                    });
                }
                // v2.34: pg_stat — COPY's counts commit with it.
                exec::pgstat_commit(&mut guard, session.sid, xid);
                retire_txn(&mut guard, xid);
                auto_vacuum(&mut guard, &writes);
                Ok(n)
            }
            Err(e) => {
                undo_all(&mut guard, &[xid], &writes);
                exec::pgstat_abort(&mut guard, session.sid, xid);
                retire_txn(&mut guard, xid);
                auto_vacuum(&mut guard, &writes);
                Err(e)
            }
        }
    }
}

/// v0.10: `COPY table TO STDOUT` — CopyOutResponse, CopyData rows,
/// CopyDone, then `COPY n`.
fn handle_copy_to(
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    _wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    table: &str,
    columns: &Option<Vec<String>>,
    options: &CopyOptions,
    query: &Option<Box<sql::SelectStmt>>,
) -> io::Result<()> {
    let (cols, rows) = match copy_to_fetch(engine, session, table, columns, query) {
        Ok(r) => r,
        Err(e) => {
            send_exec_error(stream, &e)?;
            stream.flush()?;
            return Ok(());
        }
    };
    let options = with_force_quote_pos(options, &cols);
    send_copy_out(stream, &cols, &rows, &options)?;
    MsgBuilder::new(b'C')
        .cstr(&format!("COPY {}", rows.len()))
        .send(stream)?;
    stream.flush()?;
    Ok(())
}

/// v0.10: `COPY table FROM STDIN` — CopyInResponse, then CopyData until
/// CopyDone (or CopyFail), then parse+insert and `COPY n`.
fn handle_copy_from(
    reader: &mut TcpStream,
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    table: &str,
    columns: &Option<Vec<String>>,
    options: &CopyOptions,
) -> io::Result<()> {
    if let Some(t) = &session.txn {
        if t.failed {
            send_error(
                stream,
                "25P02",
                "current transaction is aborted, commands ignored until end of transaction block",
            )?;
            stream.flush()?;
            return Ok(());
        }
    }
    // Resolve the column count first (validates table/columns).
    let ncols = match copy_from_ncols(engine, session.sid, table, columns) {
        Ok(n) => n,
        Err(e) => {
            send_exec_error(stream, &e)?;
            stream.flush()?;
            return Ok(());
        }
    };
    // CopyInResponse.
    let fmt: i8 = match options.format {
        CopyFormat::Text => 0,
        CopyFormat::Csv => 1,
        CopyFormat::Json => 0,
    };
    let mut b = MsgBuilder::new(b'G');
    b.u8(fmt as u8).i16(ncols as i16);
    for _ in 0..ncols {
        b.i16(0);
    }
    b.send(stream)?;
    stream.flush()?;
    // Collect CopyData until CopyDone / CopyFail.
    let data = match copy_from_read(reader)? {
        CopyFromRead::Done(d) => d,
        CopyFromRead::SqlError(code, msg) => {
            send_error(stream, &code, &msg)?;
            stream.flush()?;
            return Ok(());
        }
    };
    // Parse + insert.
    match copy_from_ingest(engine, wal, session, table, columns, options, ncols, &data) {
        Ok(n) => {
            MsgBuilder::new(b'C')
                .cstr(&format!("COPY {}", n))
                .send(stream)?;
        }
        Err(e) => {
            send_exec_error(stream, &e)?;
        }
    }
    stream.flush()?;
    Ok(())
}

/// v0.17: extended-protocol COPY — driven from `handle_execute` when the
/// portal's statement is `Stmt::Copy`. Uses the shared fetch/format/ingest
/// helpers; errors go through `protocol_error` (ErrorResponse + mark the
/// transaction failed + wait for Sync), matching extended-protocol
/// recovery semantics.
///
/// Wire sequence for COPY TO: CopyOutResponse ('H'), CopyData ('d') * N,
/// CopyDone ('c'), CommandComplete ('C').
/// Wire sequence for COPY FROM: CopyInResponse ('G'), then the server
/// reads CopyData ('d') / CopyDone ('c') / CopyFail ('f'), then
/// CommandComplete ('C') or ErrorResponse.
fn handle_copy_extended(
    reader: &mut TcpStream,
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    portal_name: &str,
    table: &str,
    columns: &Option<Vec<String>>,
    to_stdout: bool,
    options: &CopyOptions,
    query: &Option<Box<sql::SelectStmt>>,
) -> io::Result<()> {
    // v2.37: same per-statement context as run_statement installs.
    install_statement_context(session);
    // v0.17: READ ONLY enforcement applies to extended COPY too (COPY
    // FROM is a write; COPY TO is a read).
    if !to_stdout && effective_read_only(session) {
        return protocol_error(
            stream,
            session,
            "25006",
            "cannot execute COPY in a read-only transaction",
        );
    }
    if to_stdout {
        let (cols, rows) = match copy_to_fetch(engine, session, table, columns, query) {
            Ok(r) => r,
            Err(e) => return protocol_error(stream, session, e.code, &e.message),
        };
        let options = with_force_quote_pos(options, &cols);
        send_copy_out(stream, &cols, &rows, &options)?;
        let tag = format!("COPY {}", rows.len());
        MsgBuilder::new(b'C').cstr(&tag).send(stream)?;
        let portal = session.portals.get_mut(portal_name).unwrap();
        portal.done = true;
        portal.last_tag = Some(tag);
        stream.flush()?;
        Ok(())
    } else {
        // Resolve the column count first (validates table/columns).
        let ncols = match copy_from_ncols(engine, session.sid, table, columns) {
            Ok(n) => n,
            Err(e) => return protocol_error(stream, session, e.code, &e.message),
        };
        // CopyInResponse.
        let fmt: i8 = match options.format {
            CopyFormat::Text => 0,
            CopyFormat::Csv => 1,
            CopyFormat::Json => 0,
        };
        let mut b = MsgBuilder::new(b'G');
        b.u8(fmt as u8).i16(ncols as i16);
        for _ in 0..ncols {
            b.i16(0);
        }
        b.send(stream)?;
        stream.flush()?;
        // Collect CopyData until CopyDone / CopyFail.
        let data = match copy_from_read(reader)? {
            CopyFromRead::Done(d) => d,
            CopyFromRead::SqlError(code, msg) => {
                return protocol_error(stream, session, &code, &msg);
            }
        };
        // Parse + insert.
        match copy_from_ingest(engine, wal, session, table, columns, options, ncols, &data) {
            Ok(n) => {
                let tag = format!("COPY {}", n);
                MsgBuilder::new(b'C').cstr(&tag).send(stream)?;
                let portal = session.portals.get_mut(portal_name).unwrap();
                portal.done = true;
                portal.last_tag = Some(tag);
                stream.flush()?;
                Ok(())
            }
            Err(e) => protocol_error(stream, session, e.code, &e.message),
        }
    }
}

// ---------------------------------------------------------------------------
// v0.5: MVCC transactions
// ---------------------------------------------------------------------------

fn cmd(tag: &str) -> ExecResult {
    ExecResult::Command {
        tag: tag.to_string(),
    }
}

fn err_25001(msg: impl Into<String>) -> ExecError {
    ExecError {
        detail: None,
        hint: None,
        code: "25001",
        message: msg.into(),
    }
}

/// Statements that may still run while the transaction is aborted: they end
/// it or rewind it to a savepoint. Everything else is 25P02.
fn allowed_in_aborted(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Rollback { .. } | Stmt::RollbackTo { .. } | Stmt::Commit { .. }
    )
}

// ---------------------------------------------------------------------------
// v0.16: SQL cursors (DECLARE / FETCH / CLOSE / MOVE)
// ---------------------------------------------------------------------------

/// Resolve a FETCH/MOVE direction to `(start, end, new_pos)` against a
/// materialized cursor with `len` rows. `pos` is the current row index
/// (`-1` = before the first row, `len` = after the last row): Postgres
/// leaves the cursor *on* the last row retrieved, so RELATIVE moves from
/// the current row, BACKWARD excludes it, and NEXT skips past it.
/// Indices are clamped into `[0, len]`; an empty window parks the cursor
/// after the last row (forward) or before the first row (backward).
pub(crate) fn cursor_window(dir: &FetchDir, pos: i64, len: usize) -> (usize, usize, i64) {
    let n = len as i64;
    enum Kind {
        Fwd,
        Bwd,
        At,
    }
    let (s, e, kind): (i64, i64, Kind) = match dir {
        FetchDir::Forward(None) => (pos + 1, n, Kind::Fwd),
        FetchDir::Forward(Some(c)) if *c >= 0 => (pos + 1, pos + 1 + c, Kind::Fwd),
        // A negative count reverses direction, like Postgres.
        FetchDir::Forward(Some(c)) => (pos + c, pos, Kind::Bwd),
        FetchDir::Backward(None) => (0, pos, Kind::Bwd),
        FetchDir::Backward(Some(c)) if *c >= 0 => (pos - c, pos, Kind::Bwd),
        FetchDir::Backward(Some(c)) => (pos + 1, pos + 1 - c, Kind::Fwd),
        FetchDir::Absolute(c) => {
            // ABSOLUTE 0 parks before the first row and returns nothing.
            if *c == 0 {
                return (0, 0, -1);
            }
            let t = if *c > 0 { c - 1 } else { n + c };
            (t, t + 1, Kind::At)
        }
        FetchDir::Relative(c) => (pos + c, pos + c + 1, Kind::At),
        FetchDir::First => (0, 1, Kind::At),
        FetchDir::Last => (n - 1, n, Kind::At),
    };
    let neg = s < 0;
    let s = s.clamp(0, n);
    let e = e.clamp(0, n);
    if s >= e {
        let new = match kind {
            Kind::Fwd => n,
            Kind::Bwd => -1,
            Kind::At => {
                if neg {
                    -1
                } else {
                    n
                }
            }
        };
        return (0, 0, new);
    }
    let new = match kind {
        // v0.83: PG leaves the cursor AFTER the last row when a forward
        // fetch/move runs to the end (e == n), not ON the last row —
        // otherwise a following BACKWARD ALL would miss the last row.
        Kind::Fwd => {
            if e == n {
                // v2.47: a counted fetch that received its FULL
                // count stops ON the last returned row even when
                // that row is the result's final one (PG19 portal
                // semantics — WHERE CURRENT OF must find the cursor
                // positioned there). Only a fetch that ran out of
                // rows, or FORWARD ALL, parks after the last row.
                match dir {
                    FetchDir::Forward(Some(c)) if *c >= 0 && (e - s) >= *c => e - 1,
                    _ => n,
                }
            } else {
                e - 1
            }
        }
        // v0.83: PG leaves the cursor BEFORE the first row when a backward
        // fetch/move runs to the start (s == 0), not ON the first row.
        // v2.12: that rule is for running INTO the start (BACKWARD ALL,
        // or a count larger than the remaining rows — the clamped
        // window). A backward fetch that lands exactly on the first
        // row leaves the cursor ON it (PG19 SPI semantics: FETCH
        // PRIOR onto row 1, then MOVE FORWARD 1 / FETCH NEXT
        // continues from row 1).
        Kind::Bwd => {
            if matches!(dir, FetchDir::Backward(None)) || neg {
                -1
            } else {
                s
            }
        }
        Kind::At => e - 1,
    };
    (s as usize, e as usize, new)
}

#[cfg(test)]
pub(crate) fn cursor_window_for_test(
    dir: &crate::sql::FetchDir,
    pos: i64,
    len: usize,
) -> (usize, usize, i64) {
    cursor_window(dir, pos, len)
}

fn cursor_declare(
    session: &mut Session,
    name: &str,
    query: &sql::SelectStmt,
    with_hold: bool,
) -> Result<ExecResult, ExecError> {
    if session.txn.is_none() && !with_hold {
        return Err(err_25001(
            "DECLARE CURSOR can only be used in transaction blocks",
        ));
    }
    if session.cursors.contains_key(name) {
        return Err(ExecError {
            detail: None,
            hint: None,
            code: "42P11",
            message: format!("cursor \"{}\" already exists", name),
        });
    }
    // v0.89: PG19 does not execute the query at DECLARE — the portal is
    // created lazily and query errors (e.g. division by zero) surface
    // at the first FETCH, not here.
    // v2.47: the WHERE CURRENT OF shape is an AST property — compute
    // it at DECLARE like PG19's portal plan.
    let shape = cursor_current_of_shape(query);
    session.cursors.insert(
        name.to_string(),
        SqlCursor {
            query: Some(query.clone()),
            cols: Vec::new(),
            rows: Vec::new(),
            tids: Vec::new(),
            held: false,
            current_of_target: shape.0,
            lock_clause: query.lock_clause,
            lock_refs: shape.1,
            pos: -1,
            with_hold,
            dead: false,
        },
    );
    Ok(cmd("DECLARE CURSOR"))
}

/// v2.12: SQL-level FETCH/MOVE against a plpgsql portal (a
/// refcursor returned from a function and fetched in the same
/// transaction). Same window model and tags as session cursors.
fn pl_portal_fetch(name: &str, dir: &FetchDir, is_move: bool) -> Result<ExecResult, ExecError> {
    let res = crate::exec::pl_portal_with(name, |p| {
        let goes_backward = matches!(dir, FetchDir::Backward(_));
        if goes_backward && !p.scroll {
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "55000",
                message: "cursor can only scan forward".to_string(),
            });
        }
        let (s, e, new_pos) = cursor_window(dir, p.pos, p.rows.len());
        p.pos = new_pos;
        let mut rows: Vec<Row> = p.rows[s..e].to_vec();
        if goes_backward {
            rows.reverse();
        }
        Ok((p.cols.clone(), rows))
    });
    let (cols, rows) = match res {
        Some(r) => r?,
        None => {
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "34000",
                message: format!("cursor \"{}\" does not exist", name),
            });
        }
    };
    let n = rows.len();
    if is_move {
        return Ok(cmd(&format!("MOVE {}", n)));
    }
    Ok(ExecResult::Dml {
        tag: format!("FETCH {}", n),
        columns: cols,
        rows,
    })
}

fn cursor_fetch(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    name: &str,
    dir: &FetchDir,
    is_move: bool,
) -> Result<ExecResult, ExecError> {
    // v2.12: a name that is not a session cursor may be a plpgsql
    // portal (returned refcursor).
    if !session.cursors.contains_key(name) {
        return pl_portal_fetch(name, dir, is_move);
    }
    // v0.89: existence and liveness check; take the lazy query out so
    // the materialization below can borrow `session` mutably.
    let query = {
        let cur = session.cursors.get_mut(name).ok_or_else(|| ExecError {
            detail: None,
            hint: None,
            code: "34000",
            message: format!("cursor \"{}\" does not exist", name),
        })?;
        if cur.dead {
            // PG19: a portal that raised an error is "dead to the
            // world" — it stays present but cannot be run (55000).
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "55000",
                message: format!("portal \"{}\" cannot be run", name),
            });
        }
        cur.query.take()
    };
    // v0.89: first FETCH materializes the DECLARE query. An execution
    // error (e.g. division by zero) marks the portal dead and aborts
    // the transaction (via txn_execute), like PG19.
    if let Some(query) = query {
        // v2.47: keep the AST for the WHERE CURRENT OF tid capture.
        let orig_query = query.clone();
        let sel = Stmt::Select(query);
        let result: Result<ExecResult, ExecError> = if session.txn.is_some() {
            txn_execute(engine, session, &sel)
        } else {
            match autocommit_execute(
                engine,
                wal,
                session.sid,
                &session.role,
                session.default_txn_read_only == Some(true),
                session.default_toast_compression,
                &sel,
            ) {
                Ok((r, notices)) => {
                    session.pending_notices.extend(notices);
                    Ok(r)
                }
                Err(e) => Err(e),
            }
        };
        match result {
            Ok(ExecResult::Select { columns, rows }) => {
                // v2.47: capture (table, ctid) per row for WHERE
                // CURRENT OF before storing the materialized rows.
                let tids = cursor_capture_tids(engine, wal, session, &orig_query, rows.len());
                let cur = session.cursors.get_mut(name).expect("cursor checked above");
                cur.cols = columns;
                cur.rows = rows;
                cur.tids = tids;
            }
            Ok(_) => {
                let cur = session.cursors.get_mut(name).expect("cursor checked above");
                cur.dead = true;
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "XX000",
                    message: "internal error: DECLARE query did not return rows".to_string(),
                });
            }
            Err(e) => {
                let cur = session.cursors.get_mut(name).expect("cursor checked above");
                cur.dead = true;
                return Err(e);
            }
        }
    }
    let cur = session.cursors.get_mut(name).ok_or_else(|| ExecError {
        detail: None,
        hint: None,
        code: "34000",
        message: format!("cursor \"{}\" does not exist", name),
    })?;
    let (s, e, new_pos) = cursor_window(dir, cur.pos, cur.rows.len());
    let mut rows: Vec<Row> = cur.rows[s..e].to_vec();
    // v0.83: PG returns BACKWARD fetch rows in reverse (newest-first) order.
    if matches!(dir, FetchDir::Backward(_)) {
        rows.reverse();
    }
    let cols = cur.cols.clone();
    cur.pos = new_pos;
    let n = rows.len();
    if is_move {
        return Ok(cmd(&format!("MOVE {}", n)));
    }
    // Dml carries rows like a SELECT but completes with the FETCH tag.
    Ok(ExecResult::Dml {
        tag: format!("FETCH {}", n),
        columns: cols,
        rows,
    })
}

/// v2.47: the WHERE CURRENT OF shape of a DECLARE query (PG19
/// execCurrent.c's discipline, at AST level). Returns
/// (capture_target, lock_refs):
/// - capture_target: (qualifier, table) whose (ctid, tableoid) the
///   companion capture reads — the single plain-table scan, or, for
///   a locking clause resolving to exactly one table, that table's
///   range entry (a self-join FOR SHARE OF a qualifies). None when
///   the shape cannot identify one row source: CTEs, DISTINCT,
///   grouping, HAVING, set operations, or an unresolved lock set.
/// - lock_refs: the locking clause's resolved table names, one per
///   FROM occurrence / OF entry (empty without a locking clause).
fn cursor_current_of_shape(q: &sql::SelectStmt) -> (Option<(String, String)>, Vec<String>) {
    // All plain-table range entries, descending into join trees
    // (the parser folds comma-separated FROM items into one Join).
    fn collect_tables(item: &sql::FromItem, out: &mut Vec<(String, String)>) {
        match item {
            sql::FromItem::Table { name, alias, .. } => {
                out.push((alias.clone().unwrap_or_else(|| name.clone()), name.clone()));
            }
            sql::FromItem::Join { left, right, .. } => {
                collect_tables(left, out);
                collect_tables(right, out);
            }
            _ => {}
        }
    }
    let mut all_tables: Vec<(String, String)> = Vec::new();
    for item in &q.from {
        collect_tables(item, &mut all_tables);
    }
    // Resolve a range-table reference (alias or table name) to its
    // (qualifier, table) FROM entry.
    let resolve = |r: &str| -> Option<(String, String)> {
        all_tables
            .iter()
            .find(|(qual, name)| qual == r || name == r)
            .cloned()
    };
    let mut lock_pairs: Vec<(String, String)> = Vec::new();
    if q.lock_clause {
        if q.for_update_of.is_empty() {
            lock_pairs = all_tables.clone();
        } else {
            for r in &q.for_update_of {
                if let Some(p) = resolve(r) {
                    lock_pairs.push(p);
                }
            }
        }
    }
    let lock_refs: Vec<String> = lock_pairs.iter().map(|(_, t)| t.clone()).collect();
    if !q.with.is_empty()
        || q.distinct
        || !q.distinct_on.is_empty()
        || !q.group_by.is_empty()
        || q.having.is_some()
        || q.set_op.is_some()
    {
        return (None, lock_refs);
    }
    if q.lock_clause {
        // Exactly one locked range entry (counting multiplicity)
        // can supply the current row.
        if lock_pairs.len() == 1 {
            return (Some(lock_pairs[0].clone()), lock_refs);
        }
        return (None, lock_refs);
    }
    if q.from.len() != 1 {
        return (None, lock_refs);
    }
    match &q.from[0] {
        sql::FromItem::Table { name, alias, .. } => (
            Some((alias.clone().unwrap_or_else(|| name.clone()), name.clone())),
            lock_refs,
        ),
        _ => (None, lock_refs),
    }
}

/// v2.47: capture per-row (table, ctid offset) for a freshly
/// materialized cursor by running a companion query — the same
/// FROM/WHERE/ORDER/LIMIT with `ctid, tableoid` as the select list.
/// Best-effort: any shape or execution mismatch yields an empty
/// vector (WHERE CURRENT OF then fails PG19's simply-updatable
/// check, exactly as a non-qualifying scan should).
fn cursor_capture_tids(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    query: &sql::SelectStmt,
    expect_rows: usize,
) -> Vec<Option<(String, u32)>> {
    let empty: Vec<Option<(String, u32)>> = Vec::new();
    let Some((qual, _)) = cursor_current_of_shape(query).0 else {
        return empty;
    };
    // Aggregates / window functions / SRFs in the select list break
    // the 1:1 row correspondence the companion relies on.
    let mut bad = false;
    for item in &query.items {
        if let sql::SelectItem::Expr { expr, .. } = item {
            if exec::contains_agg(expr) || exec::contains_window(expr) {
                bad = true;
            }
            exec::expr_walk(expr, &mut |e| {
                if let sql::Expr::Func { name, .. } = e {
                    if matches!(
                        name.as_str(),
                        "generate_series" | "generate_subscripts" | "unnest"
                    ) {
                        bad = true;
                    }
                }
            });
        }
    }
    if bad {
        return empty;
    }
    let mut companion = query.clone();
    companion.items = vec![
        sql::SelectItem::Expr {
            expr: sql::Expr::Column {
                table: Some(qual.clone()),
                name: "ctid".to_string(),
            },
            alias: None,
        },
        sql::SelectItem::Expr {
            expr: sql::Expr::Column {
                table: Some(qual),
                name: "tableoid".to_string(),
            },
            alias: None,
        },
    ];
    companion.for_update = false;
    companion.lock_clause = false;
    companion.for_update_of = Vec::new();
    let sel = Stmt::Select(companion);
    let result = if session.txn.is_some() {
        txn_execute(engine, session, &sel)
    } else {
        match autocommit_execute(
            engine,
            wal,
            session.sid,
            &session.role,
            session.default_txn_read_only == Some(true),
            session.default_toast_compression,
            &sel,
        ) {
            Ok((r, notices)) => {
                session.pending_notices.extend(notices);
                Ok(r)
            }
            Err(e) => Err(e),
        }
    };
    let rows = match result {
        Ok(ExecResult::Select { rows, .. }) => rows,
        _ => return empty,
    };
    if rows.len() != expect_rows {
        return empty;
    }
    let guard = lock_engine(engine);
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let entry = match (r.first(), r.get(1)) {
            (Some(Value::Tid(_, off)), Some(Value::Int(oid))) => {
                // v2.63: the ctid offset is PG's 1-based
                // FirstOffsetNumber form; the executor's CURRENT OF
                // resolution wants the 0-based row position.
                exec::table_name_by_oid(&guard.db, *oid as u32).map(|t| (t, off.saturating_sub(1)))
            }
            _ => None,
        };
        match entry {
            Some(e) => out.push(Some(e)),
            None => return empty,
        }
    }
    out
}

/// v2.47: WHERE CURRENT OF validation + install (PG19
/// execCurrent.c). On success the executor's thread-local holds the
/// cursor row's (table, ctid offset); the checks and messages mirror
/// execCurrent.c's order: existence, held, FOR UPDATE reference,
/// simply-updatable shape / positioning (their relative order swaps
/// with the presence of a locking clause, as in PG).
fn install_current_of(session: &Session, stmt: &Stmt) -> Result<(), ExecError> {
    let (table, where_) = match stmt {
        Stmt::Update { table, where_, .. } => (table, where_),
        Stmt::Delete { table, where_, .. } => (table, where_),
        _ => return Ok(()),
    };
    let Some(sql::Expr::CurrentOf(name)) = where_ else {
        return Ok(());
    };
    let err = |code: &'static str, message: String| ExecError {
        detail: None,
        hint: None,
        code,
        message,
    };
    let Some(cur) = session.cursors.get(name) else {
        return Err(err("34000", format!("cursor \"{}\" does not exist", name)));
    };
    if cur.held || (session.txn.is_none() && cur.with_hold) {
        return Err(err(
            "24000",
            format!("cursor \"{}\" is held from a previous transaction", name),
        ));
    }
    let positioned = cur.pos >= 0 && (cur.pos as usize) < cur.rows.len();
    let not_positioned = || {
        err(
            "24000",
            format!("cursor \"{}\" is not positioned on a row", name),
        )
    };
    let not_updatable = || {
        err(
            "24000",
            format!(
                "cursor \"{}\" is not a simply updatable scan of table \"{}\"",
                name, table
            ),
        )
    };
    if cur.lock_clause {
        // PG19 execCurrent.c: the locking clause's references to
        // the target table are checked before positioning.
        let refs = cur.lock_refs.iter().filter(|t| *t == table).count();
        if refs == 0 {
            return Err(err(
                "24000",
                format!(
                    "cursor \"{}\" does not have a FOR UPDATE/SHARE reference to table \"{}\"",
                    name, table
                ),
            ));
        }
        if refs > 1 {
            return Err(err(
                "24000",
                format!(
                    "cursor \"{}\" has multiple FOR UPDATE/SHARE references to table \"{}\"",
                    name, table
                ),
            ));
        }
        if !positioned {
            return Err(not_positioned());
        }
    } else {
        // Without a locking clause, PG19 establishes the
        // simply-updatable scan before testing positioning.
        if cur.current_of_target.is_none() {
            return Err(not_updatable());
        }
        if !positioned {
            return Err(not_positioned());
        }
    }
    let Some(Some((cap_table, off))) = cur.tids.get(cur.pos as usize) else {
        return Err(not_updatable());
    };
    // v2.55 finisher: cap_table is the table's STORAGE KEY
    // (table_name_by_oid returns the map key — schema-qualified
    // since v2.55), while `table` is the UPDATE/DELETE target as
    // written. Compare leaf-to-leaf so a schema-qualified capture
    // matches a bare target (and vice versa); the row actually
    // updated is the captured (cap_table, off) either way.
    if cap_table != table
        && cap_table.rsplit('.').next().unwrap_or(cap_table)
            != table.rsplit('.').next().unwrap_or(table)
    {
        return Err(not_updatable());
    }
    crate::exec::set_current_of_row(Some((cap_table.clone(), *off)));
    Ok(())
}

fn cursor_close(session: &mut Session, name: Option<&str>) -> Result<ExecResult, ExecError> {
    match name {
        Some(n) => {
            // v2.12: fall back to the plpgsql portal registry.
            if session.cursors.remove(n).is_none() && !crate::exec::pl_portal_remove(n) {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "34000",
                    message: format!("cursor \"{}\" does not exist", n),
                });
            }
        }
        None => {
            session.cursors.clear();
            crate::exec::pl_portals_clear();
        }
    }
    Ok(cmd("CLOSE CURSOR"))
}

/// Execute one statement with MVCC transaction semantics:
/// - transaction control statements manipulate the session's txn state;
/// - `CHECKPOINT` snapshots the committed engine and truncates the WAL;
///   refused inside a transaction block, like Postgres;
/// - `VACUUM` reclaims dead row versions; refused inside a transaction
///   block, like Postgres (automatic cleanup still runs after every
///   commit/abort);
/// - inside an explicit transaction, data statements run under the
///   transaction's snapshot with its xid as owner (a failure aborts the
///   transaction);
/// - in autocommit each statement is its own transaction: it gets an xid,
///   runs, its write set is WAL-logged + fsynced, and the xid retires.
///   Statement atomicity comes from the executor's validate-then-apply
///   discipline: a failed statement stages no writes, so there is nothing
///   to undo — and nothing is logged for it.
/// v0.17: effective read-only-ness for the next statement. Inside an
/// explicit transaction the transaction's own mode governs (set at BEGIN
/// from the statement's modes or the session defaults); in autocommit
/// the `default_transaction_read_only` GUC governs.
fn effective_read_only(session: &Session) -> bool {
    match &session.txn {
        Some(t) => t.read_only == Some(true),
        None => session.default_txn_read_only == Some(true),
    }
}

/// v0.17: classify a statement for read-only enforcement. Returns the
/// command name for the 25006 error when the statement writes or locks
/// rows and the session is read-only; None when the statement is a
/// pure read (or transaction/session control, which must stay usable).
/// v0.17: which DML/DDL statements a read-only transaction rejects.
/// v0.89: PostgreSQL lets a read-only transaction write TEMPORARY
/// tables (only permanent relations are protected), so statements
/// whose every written target is a session-temp table are allowed;
/// `CREATE TEMP TABLE` / `CREATE TEMP ... AS` are allowed too.
fn read_only_violation(
    db: &crate::storage::Database,
    session: &Session,
    stmt: &Stmt,
) -> Option<&'static str> {
    /// Every name in `names` resolves to a session-temp table.
    fn all_temp(db: &crate::storage::Database, session: &Session, names: &[String]) -> bool {
        !names.is_empty() && names.iter().all(|n| db.is_temp_table(session.sid, n))
    }
    match stmt {
        Stmt::Insert { table, .. } if all_temp(db, session, std::slice::from_ref(table)) => None,
        Stmt::Insert { .. } => Some("INSERT"),
        Stmt::Update { table, .. } if all_temp(db, session, std::slice::from_ref(table)) => None,
        Stmt::Update { .. } => Some("UPDATE"),
        Stmt::Delete { table, .. } if all_temp(db, session, std::slice::from_ref(table)) => None,
        Stmt::Delete { .. } => Some("DELETE"),
        Stmt::Merge { table, .. } if all_temp(db, session, std::slice::from_ref(table)) => None,
        Stmt::Merge { .. } => Some("MERGE"),
        // COPY FROM STDIN writes; COPY TO STDOUT is a read.
        Stmt::Copy { to_stdout, .. } => {
            if *to_stdout {
                None
            } else {
                Some("COPY")
            }
        }
        Stmt::Truncate { tables, .. } if all_temp(db, session, tables) => None,
        Stmt::Truncate { .. } => Some("TRUNCATE"),
        Stmt::Select(s) if s.for_update => Some("SELECT FOR UPDATE"),
        // DDL (schema and privilege changes are writes).
        Stmt::CreateTable { temp: true, .. } => None,
        Stmt::CreateTable { .. } => Some("CREATE TABLE"),
        // v0.48: CTAS is a write too (PG19: "cannot execute CREATE
        // TABLE AS in a read-only transaction").
        Stmt::CreateTableAs { temp: true, .. } => None,
        Stmt::CreateTableAs { .. } => Some("CREATE TABLE AS"),
        Stmt::AlterTable { name, .. } if all_temp(db, session, std::slice::from_ref(name)) => None,
        Stmt::AlterTable { .. } => Some("ALTER TABLE"),
        Stmt::DropTable { names, .. } if all_temp(db, session, names) => None,
        Stmt::DropTable { .. } => Some("DROP TABLE"),
        Stmt::CreateIndex { table, .. } if all_temp(db, session, std::slice::from_ref(table)) => {
            None
        }
        Stmt::CreateIndex { .. } => Some("CREATE INDEX"),
        Stmt::DropIndex { .. } => Some("DROP INDEX"),
        Stmt::CreateView { .. } => Some("CREATE VIEW"),
        Stmt::DropView { .. } => Some("DROP VIEW"),
        Stmt::CreateSequence { .. } => Some("CREATE SEQUENCE"),
        Stmt::AlterSequence { .. } => Some("ALTER SEQUENCE"),
        Stmt::DropSequence { .. } => Some("DROP SEQUENCE"),
        // v0.22: bounded CREATE TYPE.
        Stmt::CreateType { .. } => Some("CREATE TYPE"),
        Stmt::DropType { .. } => Some("DROP TYPE"),
        // v0.85: domain DDL.
        Stmt::CreateDomain { .. } => Some("CREATE DOMAIN"),
        Stmt::AlterDomain { .. } => Some("ALTER DOMAIN"),
        Stmt::DropDomain { .. } => Some("DROP DOMAIN"),
        Stmt::CreateRole { .. } => Some("CREATE ROLE"),
        Stmt::AlterRole { .. } => Some("ALTER ROLE"),
        Stmt::DropRole { .. } => Some("DROP ROLE"),
        // v1.95: policy DDL tags.
        Stmt::CreatePolicy { .. } => Some("CREATE POLICY"),
        Stmt::AlterPolicy { .. } => Some("ALTER POLICY"),
        Stmt::DropPolicy { .. } => Some("DROP POLICY"),
        Stmt::Grant { .. } => Some("GRANT"),
        Stmt::Revoke { .. } => Some("REVOKE"),
        Stmt::AlterGroup { .. } => Some("ALTER GROUP"),
        Stmt::LockTable { .. } => Some("LOCK TABLE"),
        Stmt::AlterDefaultPrivileges { .. } => Some("ALTER DEFAULT PRIVILEGES"),
        Stmt::GrantRole { .. } => Some("GRANT"),
        Stmt::RevokeRole { .. } => Some("REVOKE"),
        _ => None,
    }
}

/// v0.17: GUC metadata for the tiny supported set. Only
/// `default_transaction_read_only` is honored; anything else is 42704.
/// v0.29: `bytea_output` added.
fn guc_value(session: &Session, name: &str) -> Option<String> {
    // v1.86: the DateStyle boot value comes from PGDATESTYLE (like
    // real PG), so SHOW/RESET report it instead of the compiled
    // "ISO, MDY" default.
    if name == "datestyle" && !session.gucs.contains_key("datestyle") {
        if let Ok(v) = std::env::var("PGDATESTYLE") {
            if !v.trim().is_empty() {
                if let Ok(canon) = validate_generic_guc("datestyle", &v) {
                    return Some(canon);
                }
            }
        }
    }
    match name {
        "default_transaction_read_only" => Some(
            if session.default_txn_read_only == Some(true) {
                "on"
            } else {
                "off"
            }
            .to_string(),
        ),
        "bytea_output" => Some(
            match session.bytea_output {
                crate::storage::ByteaOutput::Hex => "hex",
                crate::storage::ByteaOutput::Escape => "escape",
            }
            .to_string(),
        ),
        // v0.41: `default_toast_compression` is a real session GUC now
        // (PG19 enum GUC): pglz or lz4, default pglz (matching PG19).
        "default_toast_compression" => Some(session.default_toast_compression.name().to_string()),
        "server_version" => Some(SERVER_VERSION.to_string()),
        "server_version_num" => Some(SERVER_VERSION_NUM.to_string()),
        "transaction_isolation" => {
            let level = session
                .txn
                .as_ref()
                .map(|t| t.level)
                .or(session.next_txn_level)
                .or(session.default_txn_level)
                .unwrap_or(IsolationLevel::ReadCommitted);
            Some(
                match level {
                    IsolationLevel::ReadCommitted => "read committed",
                    IsolationLevel::RepeatableRead => "repeatable read",
                    IsolationLevel::Serializable => "serializable",
                }
                .to_string(),
            )
        }
        // v1.07: `default_transaction_isolation` (read committed when
        // unset).
        "default_transaction_isolation" => Some(
            match session
                .default_txn_level
                .unwrap_or(IsolationLevel::ReadCommitted)
            {
                IsolationLevel::ReadCommitted => "read committed",
                IsolationLevel::RepeatableRead => "repeatable read",
                IsolationLevel::Serializable => "serializable",
            }
            .to_string(),
        ),
        // v1.07: `default_transaction_deferrable` (off when unset).
        "default_transaction_deferrable" => Some(
            (if session.default_txn_deferrable == Some(true) {
                "on"
            } else {
                "off"
            })
            .to_string(),
        ),
        // v1.07: current-transaction read-only/deferrable (PG19).
        "transaction_read_only" => Some(
            (if session
                .txn
                .as_ref()
                .and_then(|t| t.read_only)
                .or(session.next_txn_read_only)
                .or(session.default_txn_read_only)
                .unwrap_or(false)
            {
                "on"
            } else {
                "off"
            })
            .to_string(),
        ),
        "transaction_deferrable" => Some(
            (if session
                .txn
                .as_ref()
                .and_then(|t| t.deferrable)
                .or(session.next_txn_deferrable)
                .or(session.default_txn_deferrable)
                .unwrap_or(false)
            {
                "on"
            } else {
                "off"
            })
            .to_string(),
        ),
        // v1.07: `role` / `session_user` (PG19).
        "role" => Some(session.role.clone()),
        "session_user" => Some(session.session_user.clone()),
        "session_authorization" => Some(session.session_user.clone()),
        // v1.07: generic validated GUCs (stored value or compiled
        // default). v2.11: custom variable classes share the storage;
        // their compiled default is the empty string.
        _ if is_generic_guc(name) || is_custom_guc(name) => {
            // v2.11: a custom name PG19 would not recognize (bad
            // syntax, or an unknown name under the reserved plpgsql
            // prefix) is unrecognized here too (42704 upstream).
            if is_custom_guc(name) && !custom_guc_recognized(session, name) {
                return None;
            }
            Some(session.gucs.get(name).cloned().unwrap_or_else(|| {
                if is_custom_guc(name) {
                    String::new()
                } else {
                    guc_default(name).to_string()
                }
            }))
        }
        _ => None,
    }
}

/// v0.17: `SET TRANSACTION mode [, ...]` — applies the modes to the
/// current transaction (like PG). With no transaction open it is a
/// no-op returning the SET tag (PG would emit a WARNING; we have no
/// NOTICE channel). Unlike PG we accept it after the first statement;
/// the new modes apply going forward.
/// v1.07: PG19 semantics — the modes go through the check hooks
/// (`check_transaction_read_only/isolation/deferrable`, all 25001):
/// read-only -> read-write is forbidden in a subtransaction and after
/// the first snapshot; isolation changes are forbidden after the first
/// snapshot and in a subtransaction; deferrable changes are forbidden
/// in a subtransaction and after the first snapshot. Successful changes
/// push a GUC-stack entry so ROLLBACK TO SAVEPOINT reverts them (PG19
/// routes SET TRANSACTION through the GUC stack). `SET TRANSACTION
/// SNAPSHOT 'id'` validates the identifier (22023 on bad chars) and
/// reports 42704 for a well-formed but unknown snapshot — we do not
/// implement imported snapshots.
fn stmt_set_transaction(
    session: &mut Session,
    level: Option<IsolationLevel>,
    read_only: Option<bool>,
    deferrable: Option<bool>,
    snapshot: Option<String>,
    local: bool,
) -> Result<ExecResult, ExecError> {
    // PG19: SET LOCAL is rejected outside a transaction block (the
    // generic SET LOCAL check in stmt_set_guc does not cover this
    // path).
    if local && session.txn.is_none() {
        return Err(err_25001(
            "SET LOCAL can only be used within a transaction block",
        ));
    }
    if let Some(id) = snapshot {
        return stmt_set_transaction_snapshot(session, &id);
    }
    let Some(t) = session.txn.as_mut() else {
        // Outside: store for the NEXT transaction (one-shot).
        if level.is_some() {
            session.next_txn_level = level;
        }
        if read_only.is_some() {
            session.next_txn_read_only = read_only;
        }
        if deferrable.is_some() {
            session.next_txn_deferrable = deferrable;
        }
        return Ok(ExecResult::Command {
            tag: "SET".to_string(),
        });
    };
    // Inside a transaction: run PG19's check hooks.
    let subtxn = !t.savepoints.is_empty();
    let snap_set = t.first_snapshot_set;
    let err_25001 = |msg: &str| ExecError {
        detail: None,
        hint: None,
        code: "25001",
        message: msg.to_string(),
    };
    // check_transaction_read_only: r/o -> r/w is forbidden in a
    // subtransaction and after the first snapshot.
    if let Some(ro) = read_only {
        let cur_ro = t
            .read_only
            .or(session.default_txn_read_only)
            .unwrap_or(false);
        if !ro && cur_ro {
            if subtxn {
                return Err(err_25001(
                    "cannot set transaction read-write mode inside a read-only transaction",
                ));
            }
            if snap_set {
                return Err(err_25001(
                    "transaction read-write mode must be set before any query",
                ));
            }
        }
    }
    // check_transaction_isolation: changes forbidden after the first
    // snapshot; subtransactions may only set the existing value.
    if let Some(l) = level {
        if l != t.level {
            if snap_set {
                return Err(err_25001(
                    "SET TRANSACTION ISOLATION LEVEL must be called before any query",
                ));
            }
            if subtxn {
                return Err(err_25001(
                    "SET TRANSACTION ISOLATION LEVEL must not be called in a subtransaction",
                ));
            }
        }
    }
    // check_transaction_deferrable: forbidden in a subtransaction and
    // after the first snapshot (PG checks the subtransaction first,
    // unconditionally).
    if deferrable.is_some() {
        if subtxn {
            return Err(err_25001(
                "SET TRANSACTION [NOT] DEFERRABLE cannot be called within a subtransaction",
            ));
        }
        if snap_set {
            return Err(err_25001(
                "SET TRANSACTION [NOT] DEFERRABLE must be called before any query",
            ));
        }
    }
    // All checks passed: record the pre-change characteristics for
    // ROLLBACK TO SAVEPOINT, then apply.
    let changed = level.is_some_and(|l| l != t.level)
        || read_only.is_some_and(|ro| Some(ro) != t.read_only)
        || deferrable.is_some_and(|d| Some(d) != t.deferrable);
    if changed {
        t.guc_stack.push(GucStackEntry {
            name: "transaction_characteristics",
            is_local: local,
            saved: SavedGuc::TxnChars {
                read_only: t.read_only,
                level: t.level,
                deferrable: t.deferrable,
            },
        });
    }
    if let Some(l) = level {
        t.level = l;
    }
    if let Some(ro) = read_only {
        t.read_only = Some(ro);
    }
    if let Some(d) = deferrable {
        t.deferrable = Some(d);
    }
    Ok(ExecResult::Command {
        tag: "SET".to_string(),
    })
}

/// v1.07: `SET TRANSACTION SNAPSHOT 'snapshot-id'` (PG19). The
/// identifier may only contain `0-9`, `A-F` and `-` (22023
/// "invalid snapshot identifier" otherwise); a well-formed but
/// unknown id is 42704 ("snapshot ... does not exist") — we do not
/// implement imported snapshots.
fn stmt_set_transaction_snapshot(session: &mut Session, id: &str) -> Result<ExecResult, ExecError> {
    if session.txn.is_none() {
        // PG19: WarnNoTransactionBlock — a warning, statement succeeds.
        return Ok(ExecResult::Command {
            tag: "SET".to_string(),
        });
    }
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c) || c == '-')
    {
        return Err(ExecError {
            detail: None,
            hint: None,
            code: "22023",
            message: format!("invalid snapshot identifier: {:?}", id),
        });
    }
    Err(ExecError {
        detail: None,
        hint: None,
        code: "42704",
        message: format!("snapshot {:?} does not exist", id),
    })
}

/// v1.07: SET ROLE (the "role" GUC; PG19 `check_role`/`assign_role`).
/// `None` (RESET ROLE / `SET ROLE NONE`) restores the session user.
/// Otherwise the target role must exist (42704) and the session user
/// must be a superuser or a member of it (42501,
/// "permission denied to set role").
/// v1.95: SET [LOCAL] SESSION AUTHORIZATION (PG19 variable.c
/// check_session_authorization + SetSessionAuthorization): only a
/// superuser may change to a *different* user; the target becomes both
/// the session user and the current role. `None` (DEFAULT/NONE/RESET)
/// restores the authenticated user.
fn stmt_set_session_authorization(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    target: Option<String>,
    local: bool,
) -> Result<ExecResult, ExecError> {
    if local && session.txn.is_none() {
        return Err(err_25001(
            "SET LOCAL can only be used within a transaction block",
        ));
    }
    let new_user = match target {
        None => session.auth_user.clone(),
        Some(name) => {
            let name = name.to_ascii_lowercase();
            let guard = lock_engine(engine);
            let snap = guard.take_snapshot();
            // v2.48: a role created by THIS transaction must be
            // visible to SET ROLE (PG sees its own uncommitted
            // catalog changes); pass the open transaction's xid as
            // `own` instead of u64::MAX (alter_generic.sql's
            // BEGIN; CREATE ROLE ...; SET ROLE ... sections).
            let own = session.txn.as_ref().map(|t| t.xid).unwrap_or(u64::MAX);
            if guard.db.find_role(&name, &snap, own).is_none() {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "42704",
                    message: format!("role \"{}\" does not exist", name),
                });
            }
            // PG19 variable.c: "in case of multiple SETs in a single
            // session, the original authenticated user's superuserness
            // is what matters" — the test is against AuthenticatedUserId,
            // not the current session user.
            let allowed = name == session.auth_user
                || crate::storage::is_superuser_snap(
                    &guard.db,
                    &session.auth_user,
                    &snap,
                    u64::MAX,
                );
            if !allowed {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "42501",
                    message: format!(
                        "permission denied to set session authorization \"{}\"",
                        name
                    ),
                });
            }
            name
        }
    };
    push_guc_entry(session, "session_authorization", local);
    session.session_user = new_user.clone();
    session.role = new_user;
    Ok(ExecResult::Command {
        tag: "SET".to_string(),
    })
}

fn stmt_set_role(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    target: Option<String>,
    local: bool,
) -> Result<ExecResult, ExecError> {
    if local && session.txn.is_none() {
        return Err(err_25001(
            "SET LOCAL can only be used within a transaction block",
        ));
    }
    let new_role = match target {
        None => session.session_user.clone(),
        Some(name) => {
            let name = name.to_ascii_lowercase();
            let guard = lock_engine(engine);
            let snap = guard.take_snapshot();
            // v2.48: a role created by THIS transaction must be
            // visible to SET ROLE (PG sees its own uncommitted
            // catalog changes); pass the open transaction's xid as
            // `own` instead of u64::MAX (alter_generic.sql's
            // BEGIN; CREATE ROLE ...; SET ROLE ... sections).
            let own = session.txn.as_ref().map(|t| t.xid).unwrap_or(u64::MAX);
            if guard.db.find_role(&name, &snap, own).is_none() {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "42704",
                    message: format!("role \"{}\" does not exist", name),
                });
            }
            // PG19 `member_can_set_role` (auth.c
            // IsMemberOfRoleWithOption SET): a superuser, or the
            // session user reaches the target role through membership
            // edges that all carry SET OPTION (v1.96).
            let allowed =
                crate::storage::is_superuser_snap(&guard.db, &session.session_user, &snap, own)
                    || name == session.session_user
                    || crate::storage::member_can_set_role(
                        &guard.db,
                        &session.session_user,
                        &name,
                        &snap,
                        own,
                    );
            if !allowed {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "42501",
                    message: format!("permission denied to set role \"{}\"", name),
                });
            }
            name
        }
    };
    push_guc_entry(session, "role", local);
    session.role = new_role;
    Ok(ExecResult::Command {
        tag: "SET".to_string(),
    })
}

/// v0.17: boolean-ish GUC spellings, mirroring PG's accepted variants.
/// v1.91: PG's parse_bool (guc.c) accepts any non-empty prefix of
/// true/false/yes/no/on/off (checked in that order, so a bare `o`
/// resolves as `on`), the full words, and the single characters 1/0.
fn parse_bool_guc(s: &str) -> Option<bool> {
    let t = s.trim().to_ascii_lowercase();
    match t.as_str() {
        "1" => return Some(true),
        "0" => return Some(false),
        _ => {}
    }
    if t.is_empty() {
        return None;
    }
    for (word, val) in [
        ("true", true),
        ("false", false),
        ("yes", true),
        ("no", false),
        ("on", true),
        ("off", false),
    ] {
        if t.len() <= word.len() && word.starts_with(t.as_str()) {
            return Some(val);
        }
    }
    None
}

/// v1.07: isolation-level GUC spellings (`default_transaction_isolation`,
/// `transaction_isolation`). `read uncommitted` folds to read committed,
/// like PG19.
fn parse_isolation_guc(s: &str) -> Option<IsolationLevel> {
    match s.trim().to_ascii_lowercase().as_str() {
        "serializable" => Some(IsolationLevel::Serializable),
        "repeatable read" => Some(IsolationLevel::RepeatableRead),
        "read committed" | "read uncommitted" => Some(IsolationLevel::ReadCommitted),
        _ => None,
    }
}

/// v1.07: GUCs accepted with PG19-compatible validation but no engine
/// effect (planner knobs, `extra_float_digits`, `work_mem`, ...).
/// Values are validated like PG19 and stored in canonical text form in
/// `session.gucs`; absence means the compiled default (`guc_default`).
/// In-transaction changes revert via the GUC stack, like PG.
fn is_generic_guc(name: &str) -> bool {
    matches!(
        name,
        "enable_seqscan"
            | "default_statistics_target"
            | "lo_compat_privileges"
            | "enable_indexscan"
            | "enable_bitmapscan"
            | "enable_indexonlyscan"
            | "enable_hashagg"
            | "enable_hashjoin"
            | "enable_mergejoin"
            | "enable_nestloop"
            | "enable_sort"
            | "enable_memoize"
            | "enable_partitionwise_join"
            | "enable_self_join_elimination"
            | "geqo"
            | "extra_float_digits"
            | "work_mem"
            | "geqo_threshold"
            | "join_collapse_limit"
            | "from_collapse_limit"
            | "jit_above_cost"
            | "parallel_setup_cost"
            | "parallel_tuple_cost"
            | "min_parallel_table_scan_size"
            | "min_parallel_index_scan_size"
            | "max_parallel_workers_per_gather"
            | "max_parallel_workers"
            | "max_worker_processes"
            | "plan_cache_mode"
            | "lc_numeric"
            | "standard_conforming_strings"
            // v1.81: top missing PG19 GUCs (full-schedule burn-down).
            | "client_min_messages"
            | "log_min_messages"
            | "icu_validation_level"
            | "constraint_exclusion"
            | "debug_parallel_query"
            | "intervalstyle"
            | "session_replication_role"
            | "stats_fetch_consistency"
            // v2.34: pg_stat family GUCs.
            | "track_counts"
            | "track_functions"
            | "track_activities"
            | "track_io_timing"
            | "track_wal_io_timing"
            | "temp_buffers"
            | "wal_skip_threshold"
            | "synchronous_commit"
            | "max_locks_per_transaction"
            | "block_size"
            | "fsync"
            | "wal_sync_method"
            | "allow_in_place_tablespaces"
            | "password_encryption"
            | "datestyle"
            | "client_encoding"
            | "row_security"
            | "xmloption"
            | "xmlbinary"
            | "check_function_bodies"
            | "enable_material"
            // v2.41: PG19 planner GUCs the aggregates suite flips.
            | "enable_presorted_aggregate"
            | "parallel_leader_participation"
            | "enable_partitionwise_aggregate"
            | "enable_partition_pruning"
            | "enable_parallel_append"
            | "enable_incremental_sort"
            | "vacuum_cost_delay"
            | "hash_mem_multiplier"
            | "maintenance_work_mem"
            | "max_parallel_maintenance_workers"
            | "max_stack_depth"
            | "timezone"
            | "search_path"
            | "default_table_access_method"
            // v2.60: the text-search default configuration GUC
            // (PG19 guc_tables: a regconfig-valued string GUC whose
            // value the executor reads via the installed snapshot).
            | "default_text_search_config"
            // v2.65: PG19 restrict_nonsystem_relation_kind (string
            // list GUC, boot val ""; the executor enforces the
            // "view" / "foreign-table" tokens via the installed
            // snapshot — create_view's restriction block).
            | "restrict_nonsystem_relation_kind"
            // v2.54: PG19 developer GUC (boot val off); the
            // alter_table suite SHOWs it.
            | "allow_system_table_mods"
    )
}

/// v2.11: a dotted name is a PG19 custom variable class
/// (`plpgsql.extra_errors`, `myapp.flag`, ...): any such parameter
/// exists implicitly, holds a plain string, and defaults to "".
fn is_custom_guc(name: &str) -> bool {
    name.contains('.')
}

/// v2.11: PG19 guc.c `valid_custom_variable_name`: two or more
/// dot-separated simple identifiers — each component non-empty,
/// first char [A-Za-z_] or high-bit, later chars may add [0-9$].
fn valid_custom_guc_name(name: &str) -> bool {
    if !name.contains('.') {
        return false;
    }
    name.split('.').all(|part| {
        !part.is_empty()
            && part.chars().enumerate().all(|(i, c)| {
                if i == 0 {
                    c.is_ascii_alphabetic() || c == '_' || (c as u32) >= 0x80
                } else {
                    c.is_ascii_alphanumeric() || c == '_' || c == '$' || (c as u32) >= 0x80
                }
            })
    })
}

/// v2.11: the real `plpgsql.*` parameters (pl_handler.c
/// DefineCustom*Variable). The plpgsql prefix is reserved in this
/// engine (plpgsql is compiled in, i.e. always "loaded"), so any
/// other `plpgsql.*` name is not assignable (PG19 guc.c
/// `assignable_custom_variable_name` reserved-prefix rule).
fn is_known_plpgsql_guc(name: &str) -> bool {
    matches!(
        name,
        "plpgsql.variable_conflict"
            | "plpgsql.print_strict_params"
            | "plpgsql.check_asserts"
            | "plpgsql.extra_warnings"
            | "plpgsql.extra_errors"
    )
}

/// v2.11: whether a custom-class name is recognized for SHOW /
/// RESET / current_setting: syntactically valid, and for the
/// reserved plpgsql prefix either a real plpgsql parameter or a
/// placeholder stored by an earlier SET.
fn custom_guc_recognized(session: &Session, name: &str) -> bool {
    valid_custom_guc_name(name)
        && !(name.starts_with("plpgsql.")
            && !is_known_plpgsql_guc(name)
            && !session.gucs.contains_key(name))
}

/// v2.11: the SET-side rejection for a custom-class name, if any
/// (PG19: 42602 ERRCODE_INVALID_NAME in both failure modes).
fn custom_guc_set_error(name: &str) -> Option<ExecError> {
    if !valid_custom_guc_name(name) {
        return Some(ExecError {
            detail: Some(
                "Custom parameter names must be two or more simple identifiers separated by dots."
                    .to_string(),
            ),
            hint: None,
            code: "42602",
            message: format!("invalid configuration parameter name \"{}\"", name),
        });
    }
    if name.starts_with("plpgsql.") && !is_known_plpgsql_guc(name) {
        return Some(ExecError {
            detail: Some("\"plpgsql\" is a reserved prefix.".to_string()),
            hint: None,
            code: "42602",
            message: format!("invalid configuration parameter name \"{}\"", name),
        });
    }
    None
}

/// v2.11: the GUC transaction stack stores `&'static str` names; the
/// known generic GUCs have static spellings via `name_to_static`,
/// while custom-class names are interned once per distinct name
/// (bounded by the number of distinct names a server ever sets,
/// the same leak-once discipline as the SQLSTATE intern table).
fn guc_stack_name(name: &str) -> &'static str {
    if is_generic_guc(name) {
        return name_to_static(name);
    }
    static NAMES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, &'static str>>,
    > = std::sync::OnceLock::new();
    let map = NAMES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap();
    if let Some(s) = guard.get(name) {
        return s;
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    guard.insert(name.to_string(), leaked);
    leaked
}

/// v1.07: compiled default of a generic GUC, in canonical text form
/// (PG19 `boot_val`s).
fn guc_default(name: &str) -> &'static str {
    match name {
        "enable_partitionwise_join" => "off",
        "extra_float_digits" => "1",
        "work_mem" => "4MB",
        "geqo_threshold" => "12",
        "join_collapse_limit" | "from_collapse_limit" => "8",
        "jit_above_cost" => "100000",
        "parallel_setup_cost" => "1000",
        "parallel_tuple_cost" => "0.1",
        "min_parallel_table_scan_size" => "1024",
        "min_parallel_index_scan_size" => "64",
        "max_parallel_workers_per_gather" => "2",
        "plan_cache_mode" => "auto",
        "lc_numeric" => "C",
        "standard_conforming_strings" => "on",
        // v1.81: PG19 `boot_val`s (guc_parameters.dat).
        "client_min_messages" => "notice",
        "log_min_messages" => "warning",
        "icu_validation_level" => "warning",
        "constraint_exclusion" => "partition",
        "debug_parallel_query" => "off",
        "intervalstyle" => "postgres",
        "session_replication_role" => "origin",
        "stats_fetch_consistency" => "cache",
        // v2.34: PG19 boot_vals for the pg_stat family.
        "track_counts" => "on",
        "track_functions" => "none",
        "track_activities" => "on",
        "track_io_timing" => "off",
        "track_wal_io_timing" => "off",
        "temp_buffers" => "8MB",
        "wal_skip_threshold" => "2GB",
        "synchronous_commit" => "on",
        "max_locks_per_transaction" => "64",
        "block_size" => "8192",
        "fsync" => "on",
        "wal_sync_method" => "fdatasync",
        "allow_in_place_tablespaces" => "off",
        // v2.54: PG19 boot val for allow_system_table_mods.
        "allow_system_table_mods" => "off",
        "password_encryption" => "scram-sha-256",
        "datestyle" => "ISO, MDY",
        "client_encoding" => "UTF8",
        "row_security" => "on",
        "xmloption" => "content",
        "xmlbinary" => "base64",
        "check_function_bodies" => "on",
        "enable_material" => "on",
        "enable_partitionwise_aggregate" => "off",
        "enable_partition_pruning" => "on",
        "enable_parallel_append" => "on",
        "enable_incremental_sort" => "on",
        "vacuum_cost_delay" => "0",
        "hash_mem_multiplier" => "2.0",
        "maintenance_work_mem" => "64MB",
        "max_parallel_maintenance_workers" => "2",
        "max_stack_depth" => "100kB",
        // v2.53: pg_regress sets PGTZ=America/Los_Angeles for
        // every session; the vendored expected outputs are
        // generated in that zone. Boot with it as the default.
        "timezone" => "America/Los_Angeles",
        "search_path" => "\"$user\", public",
        "default_table_access_method" => "heap",
        // v2.65: PG19 boot val for restrict_nonsystem_relation_kind.
        "restrict_nonsystem_relation_kind" => "",
        // v1.96: PG19 boot_vals.
        "default_statistics_target" => "100",
        "lo_compat_privileges" => "off",
        _ => "on",
    }
}

/// v1.07: parse a PG19 memory-size GUC value (`work_mem`) into kB.
/// Accepts a bare integer (kB) or a `kB`/`MB`/`GB` suffix
/// (case-insensitive, `B` optional).
fn parse_memory_kb(s: &str) -> Option<i64> {
    let t = s.trim();
    // Strip an optional trailing 'B'/'b', then the unit letter.
    let t = t.strip_suffix(|c| c == 'B' || c == 'b').unwrap_or(t);
    let (num, mult) = if let Some(n) = t.strip_suffix(|c| c == 'k' || c == 'K') {
        (n, 1i64)
    } else if let Some(n) = t.strip_suffix(|c| c == 'm' || c == 'M') {
        (n, 1024)
    } else if let Some(n) = t.strip_suffix(|c| c == 'g' || c == 'G') {
        (n, 1024 * 1024)
    } else {
        (t, 1)
    };
    num.trim().parse::<i64>().ok()?.checked_mul(mult)
}

/// v1.81: validate a PG19 enum GUC value (case-insensitive) against
/// `(accepted_spelling, canonical_form)` pairs, returning the canonical
/// form. 22023 when nothing matches, like PG19's `config_enum` check.
fn validate_enum_guc(
    name: &str,
    value: &str,
    options: &[(&str, &str)],
) -> Result<String, ExecError> {
    let lower = value.trim().to_ascii_lowercase();
    for (spell, canon) in options {
        if lower == *spell {
            return Ok(canon.to_string());
        }
    }
    Err(ExecError {
        detail: None,
        hint: None,
        code: "22023",
        message: format!("invalid value for parameter \"{}\": \"{}\"", name, value),
    })
}

/// v1.81: PG19 `check_datestyle` (src/backend/commands/variable.c):
/// comma-separated tokens, each a style (ISO, SQL, Postgres, German)
/// or an order (YMD, DMY/Euro, MDY/US), at most one of each, no
/// conflicts, no unknown tokens. Returns the canonical form
/// ("ISO, MDY") PG19 stores.
fn validate_datestyle(value: &str) -> Result<String, ExecError> {
    let invalid = || ExecError {
        detail: None,
        hint: None,
        code: "22023",
        message: format!("invalid value for parameter \"datestyle\": \"{}\"", value),
    };
    let mut style: Option<&str> = None;
    let mut order: Option<&str> = None;
    // v2.46: PG19 check_datestyle — GERMAN sets DMY implicitly
    // (an explicit order token before it wins; one after it
    // overrides without a conflict).
    let mut order_implicit = false;
    let mut any = false;
    for tok in value.split(',') {
        let t = tok.trim().to_ascii_uppercase();
        if t.is_empty() {
            return Err(invalid());
        }
        any = true;
        // v2.46: PG19 check_datestyle matches EURO as a 4-char
        // prefix (EURO/EUROPE/EUROPEAN) for DMY and NONEURO as a
        // 7-char prefix (NONEUROPEAN) for MDY; POSTGRES is an
        // 8-char prefix match too.
        let (is_style, canon) = match t.as_str() {
            "ISO" => (true, "ISO"),
            "SQL" => (true, "SQL"),
            _ if t.starts_with("POSTGRES") => (true, "Postgres"),
            "GERMAN" => (true, "German"),
            "YMD" => (false, "YMD"),
            "DMY" => (false, "DMY"),
            _ if t.starts_with("EURO") => (false, "DMY"),
            "MDY" | "US" => (false, "MDY"),
            _ if t.starts_with("NONEURO") => (false, "MDY"),
            "DEFAULT" => continue,
            _ => return Err(invalid()),
        };
        if is_style {
            match style {
                Some(prev) if prev != canon => return Err(invalid()),
                _ => style = Some(canon),
            }
            if canon == "German" && order.is_none() {
                order = Some("DMY");
                order_implicit = true;
            }
        } else {
            match order {
                Some(prev) if prev != canon && !order_implicit => return Err(invalid()),
                _ => {
                    order = Some(canon);
                    order_implicit = false;
                }
            }
        }
    }
    if !any {
        return Err(invalid());
    }
    Ok(format!(
        "{}, {}",
        style.unwrap_or("ISO"),
        order.unwrap_or("MDY")
    ))
}

/// v1.81: PG19 client-encoding names (`pg_valid_client_encoding`,
/// src/common/encnames.c), canonical spellings. Case-insensitive like PG.
fn validate_client_encoding(value: &str) -> Result<String, ExecError> {
    const ENCODINGS: &[(&str, &str)] = &[
        ("sql_ascii", "SQL_ASCII"),
        ("mule_internal", "MULE_INTERNAL"),
        ("latin1", "LATIN1"),
        ("latin2", "LATIN2"),
        ("latin3", "LATIN3"),
        ("latin4", "LATIN4"),
        ("latin5", "LATIN5"),
        ("latin6", "LATIN6"),
        ("latin7", "LATIN7"),
        ("latin8", "LATIN8"),
        ("latin9", "LATIN9"),
        ("latin10", "LATIN10"),
        ("iso_8859_5", "ISO_8859_5"),
        ("iso_8859_6", "ISO_8859_6"),
        ("iso_8859_7", "ISO_8859_7"),
        ("iso_8859_8", "ISO_8859_8"),
        ("koi8r", "KOI8R"),
        ("koi8u", "KOI8U"),
        ("win866", "WIN866"),
        ("win874", "WIN874"),
        ("win1250", "WIN1250"),
        ("win1251", "WIN1251"),
        ("win1252", "WIN1252"),
        ("win1253", "WIN1253"),
        ("win1254", "WIN1254"),
        ("win1255", "WIN1255"),
        ("win1256", "WIN1256"),
        ("win1257", "WIN1257"),
        ("win1258", "WIN1258"),
        ("euc_jp", "EUC_JP"),
        ("euc_cn", "EUC_CN"),
        ("euc_kr", "EUC_KR"),
        ("euc_tw", "EUC_TW"),
        ("big5", "BIG5"),
        ("gb18030", "GB18030"),
        ("uhc", "UHC"),
        ("sjis", "SJIS"),
        ("shift_jis_2004", "SHIFT_JIS_2004"),
        ("euc_jis_2004", "EUC_JIS_2004"),
        ("utf8", "UTF8"),
    ];
    validate_enum_guc("client_encoding", value, ENCODINGS)
}

/// v1.81: rank of a PG19 message level for `client_min_messages`
/// filtering (e.g. `warning` suppresses `notice`). Canonical spellings.
fn message_level_rank(level: &str) -> i32 {
    match level {
        "debug5" => 10,
        "debug4" => 11,
        "debug3" => 12,
        "debug2" => 13,
        "debug1" => 14,
        "log" => 15,
        "info" => 16,
        "notice" => 17,
        "warning" => 18,
        "error" => 19,
        "fatal" => 20,
        "panic" => 21,
        _ => 17,
    }
}

/// v1.07: validate a value for a generic GUC like PG19, returning the
/// canonical text form. 22023 on invalid/out-of-range values, except
/// `standard_conforming_strings = off` which is 0A000 (PG19:
/// "non-standard string literals are not supported").
fn validate_generic_guc(name: &str, value: &str) -> Result<String, ExecError> {
    // v2.11: custom variable classes accept any string verbatim
    // (PG19 imposes no type check on class-placeholder parameters).
    if is_custom_guc(name) {
        return Ok(value.to_string());
    }
    let invalid = || ExecError {
        detail: None,
        hint: None,
        code: "22023",
        message: format!("invalid value for parameter \"{}\": \"{}\"", name, value),
    };
    match name {
        // Boolean planner knobs (PG19: all default on except
        // enable_partitionwise_join).
        "enable_seqscan"
        | "enable_indexscan"
        | "enable_bitmapscan"
        | "enable_indexonlyscan"
        | "enable_hashagg"
        | "enable_hashjoin"
        | "enable_mergejoin"
        | "enable_nestloop"
        | "enable_sort"
        | "enable_memoize"
        | "enable_partitionwise_join"
        | "enable_parallel_append"
        | "enable_presorted_aggregate"
        | "parallel_leader_participation"
        | "enable_self_join_elimination"
        | "geqo" => parse_bool_guc(value)
            .map(|b| (if b { "on" } else { "off" }).to_string())
            .ok_or_else(invalid),
        "extra_float_digits" => {
            let i: i64 = value.trim().parse().map_err(|_| invalid())?;
            if !(-15..=3).contains(&i) {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"extra_float_digits\" (-15 .. 3)",
                        value
                    ),
                });
            }
            Ok(i.to_string())
        }
        "work_mem" => {
            let kb = parse_memory_kb(value).ok_or_else(invalid)?;
            if kb < 64 {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "\"{}\" is outside the valid range for parameter \"work_mem\" (64kB .. 2097151MB)",
                        value
                    ),
                });
            }
            Ok(format!("{}kB", kb))
        }
        "geqo_threshold" => {
            let i: i64 = value.trim().parse().map_err(|_| invalid())?;
            if i < 2 {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"geqo_threshold\" (2 .. 2147483647)",
                        value
                    ),
                });
            }
            Ok(i.to_string())
        }
        "join_collapse_limit" | "from_collapse_limit" => {
            let i: i64 = value.trim().parse().map_err(|_| invalid())?;
            if i < 1 {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"{}\" (1 .. 2147483647)",
                        value, name
                    ),
                });
            }
            Ok(i.to_string())
        }
        "jit_above_cost" | "parallel_setup_cost" | "parallel_tuple_cost" => {
            let f: f64 = value.trim().parse().map_err(|_| invalid())?;
            let min = if name == "jit_above_cost" { -1.0 } else { 0.0 };
            if f < min {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"{}\"",
                        value, name
                    ),
                });
            }
            Ok(value.trim().to_string())
        }
        "min_parallel_table_scan_size"
        | "min_parallel_index_scan_size"
        | "max_parallel_workers_per_gather"
        | "max_parallel_workers"
        | "max_worker_processes" => {
            let i: i64 = value.trim().parse().map_err(|_| invalid())?;
            if i < 0 {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"{}\"",
                        value, name
                    ),
                });
            }
            Ok(i.to_string())
        }
        // v1.96: int GUC (PG19 range 1..10000).
        "default_statistics_target" => {
            let i: i64 = value.trim().parse().map_err(|_| invalid())?;
            if !(1..=10000).contains(&i) {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"default_statistics_target\" (1 .. 10000)",
                        value
                    ),
                });
            }
            Ok(i.to_string())
        }
        // v1.96: bool GUC (PG19 guc_tables.c).
        "lo_compat_privileges" => parse_bool_guc(value)
            .map(|b| (if b { "on" } else { "off" }).to_string())
            .ok_or_else(invalid),
        "plan_cache_mode" => match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "force_generic_plan" | "force_custom_plan" => {
                Ok(value.trim().to_ascii_lowercase())
            }
            _ => Err(invalid()),
        },
        // v1.07: locale name; accepted without catalog validation.
        "lc_numeric" => Ok(value.to_string()),
        "standard_conforming_strings" => {
            let b = parse_bool_guc(value).ok_or_else(invalid)?;
            if !b {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "0A000",
                    message: "non-standard string literals are not supported".to_string(),
                });
            }
            Ok("on".to_string())
        }
        // v1.81: PG19 message-level enums
        // (src/backend/utils/misc/guc_tables.c:
        // client_message_level_options / server_message_level_options).
        "client_min_messages" => validate_enum_guc(
            name,
            value,
            &[
                ("debug5", "debug5"),
                ("debug4", "debug4"),
                ("debug3", "debug3"),
                ("debug2", "debug2"),
                ("debug1", "debug1"),
                ("debug", "debug2"),
                ("log", "log"),
                ("info", "info"),
                ("notice", "notice"),
                ("warning", "warning"),
                ("error", "error"),
            ],
        ),
        "log_min_messages" => validate_enum_guc(
            name,
            value,
            &[
                ("debug5", "debug5"),
                ("debug4", "debug4"),
                ("debug3", "debug3"),
                ("debug2", "debug2"),
                ("debug1", "debug1"),
                ("debug", "debug2"),
                ("info", "info"),
                ("notice", "notice"),
                ("warning", "warning"),
                ("error", "error"),
                ("log", "log"),
                ("fatal", "fatal"),
                ("panic", "panic"),
            ],
        ),
        "icu_validation_level" => validate_enum_guc(
            name,
            value,
            &[
                ("disabled", "disabled"),
                ("debug5", "debug5"),
                ("debug4", "debug4"),
                ("debug3", "debug3"),
                ("debug2", "debug2"),
                ("debug1", "debug1"),
                ("warning", "warning"),
                ("error", "error"),
                ("fatal", "fatal"),
            ],
        ),
        // v1.81: PG19 enum GUCs (guc_tables.c).
        "constraint_exclusion" => validate_enum_guc(
            name,
            value,
            &[
                ("partition", "partition"),
                ("on", "on"),
                ("off", "off"),
                ("true", "on"),
                ("yes", "on"),
                ("1", "on"),
                ("false", "off"),
                ("no", "off"),
                ("0", "off"),
            ],
        ),
        "debug_parallel_query" => validate_enum_guc(
            name,
            value,
            &[
                ("off", "off"),
                ("on", "on"),
                ("regress", "regress"),
                ("true", "on"),
                ("yes", "on"),
                ("1", "on"),
                ("false", "off"),
                ("no", "off"),
                ("0", "off"),
            ],
        ),
        "intervalstyle" => validate_enum_guc(
            name,
            value,
            &[
                ("postgres", "postgres"),
                ("postgres_verbose", "postgres_verbose"),
                ("sql_standard", "sql_standard"),
                ("iso_8601", "iso_8601"),
            ],
        ),
        "session_replication_role" => validate_enum_guc(
            name,
            value,
            &[
                ("origin", "origin"),
                ("replica", "replica"),
                ("local", "local"),
            ],
        ),
        "stats_fetch_consistency" => validate_enum_guc(
            name,
            value,
            &[
                ("none", "none"),
                ("cache", "cache"),
                ("snapshot", "snapshot"),
            ],
        ),
        // v2.34: pg_stat family GUC validation (PG19 guc_tables).
        "track_functions" => validate_enum_guc(
            name,
            value,
            &[("none", "none"), ("pl", "pl"), ("all", "all")],
        ),
        "synchronous_commit" => validate_enum_guc(
            name,
            value,
            &[
                ("on", "on"),
                ("off", "off"),
                ("local", "local"),
                ("remote_write", "remote_write"),
                ("remote_apply", "remote_apply"),
                ("true", "on"),
                ("yes", "on"),
                ("1", "on"),
                ("false", "off"),
                ("no", "off"),
                ("0", "off"),
            ],
        ),
        "temp_buffers" | "wal_skip_threshold" => {
            let bare = value.trim().chars().all(|c| c.is_ascii_digit());
            let kb = if name == "temp_buffers" && bare {
                value
                    .trim()
                    .parse::<i64>()
                    .map(|b| b * 8)
                    .map_err(|_| invalid())?
            } else {
                parse_memory_kb(value).ok_or_else(invalid)?
            };
            let min_kb = if name == "temp_buffers" { 800 } else { 0 };
            if kb < min_kb {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "\"{}\" is outside the valid range for parameter \"{}\"",
                        value, name
                    ),
                });
            }
            Ok(format!("{}kB", kb))
        }
        "wal_sync_method" => {
            let v = value.trim().trim_matches('\'').to_ascii_lowercase();
            match v.as_str() {
                "open_sync" | "open_datasync" | "fdatasync" | "fsync"
                | "fsync_writethrough" => Ok(v),
                _ => Err(ExecError {
                    detail: None,
                    hint: Some(
                        "Available values: open_sync, open_datasync, fdatasync, fsync, fsync_writethrough."
                            .to_string(),
                    ),
                    code: "22023",
                    message: format!(
                        "invalid value for parameter \"wal_sync_method\": \"{}\"",
                        value.trim().trim_matches('\'')
                    ),
                }),
            }
        }
        "max_locks_per_transaction" => {
            let i: i64 = value.trim().parse().map_err(|_| invalid())?;
            if !(10..=2147483647).contains(&i) {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"max_locks_per_transaction\" (10 .. 2147483647)",
                        value
                    ),
                });
            }
            Ok(i.to_string())
        }
        "password_encryption" => validate_enum_guc(
            name,
            value,
            &[("md5", "md5"), ("scram-sha-256", "scram-sha-256")],
        ),
        // v2.42: PG19 xmloption / xmlbinary enum GUCs.
        "xmloption" => validate_enum_guc(
            name,
            value,
            &[("document", "document"), ("content", "content")],
        ),
        "xmlbinary" => validate_enum_guc(name, value, &[("base64", "base64"), ("hex", "hex")]),
        // v1.81: PG19 check_datestyle (src/backend/commands/variable.c).
        "datestyle" => validate_datestyle(value),
        // v1.81: PG19 client-encoding names (pg_valid_client_encoding).
        "client_encoding" => validate_client_encoding(value),
        // v1.81: PG19 bool GUCs.
        "row_security"
        | "check_function_bodies"
        | "enable_material"
        | "enable_partitionwise_aggregate"
        | "enable_partition_pruning"
        | "track_counts"
        | "track_activities"
        | "track_io_timing"
        | "track_wal_io_timing"
        | "fsync"
        | "allow_in_place_tablespaces"
        | "enable_incremental_sort" => parse_bool_guc(value)
            .map(|b| (if b { "on" } else { "off" }).to_string())
            .ok_or_else(invalid),
        // v1.81: PG19 real GUCs (vacuum_cost_delay: 0..100ms;
        // hash_mem_multiplier: 1.0..1000.0).
        "vacuum_cost_delay" | "hash_mem_multiplier" => {
            let f: f64 = value.trim().parse().map_err(|_| invalid())?;
            let (lo, hi) = if name == "vacuum_cost_delay" {
                (0.0, 100.0)
            } else {
                (1.0, 1000.0)
            };
            if !(lo..=hi).contains(&f) {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"{}\"",
                        value, name
                    ),
                });
            }
            Ok(value.trim().to_string())
        }
        // v1.81: PG19 int-memory GUCs (maintenance_work_mem: >=64kB;
        // max_stack_depth: >=100kB).
        "maintenance_work_mem" | "max_stack_depth" => {
            let kb = parse_memory_kb(value).ok_or_else(invalid)?;
            let min_kb = if name == "maintenance_work_mem" {
                64
            } else {
                100
            };
            if kb < min_kb {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "\"{}\" is outside the valid range for parameter \"{}\"",
                        value, name
                    ),
                });
            }
            Ok(format!("{}kB", kb))
        }
        // v1.81: PG19 int GUC (0..1024).
        "max_parallel_maintenance_workers" => {
            let i: i64 = value.trim().parse().map_err(|_| invalid())?;
            if !(0..=1024).contains(&i) {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!(
                        "{} is outside the valid range for parameter \"{}\" (0 .. 1024)",
                        value, name
                    ),
                });
            }
            Ok(i.to_string())
        }
        // v1.81: PG19 string GUCs; accepted without catalog validation
        // (like v1.07 `lc_numeric`).
        "timezone" | "search_path" => Ok(value.to_string()),
        // v2.60: default_text_search_config is a regconfig-valued
        // string GUC; PG validates the name against pg_ts_config at
        // SET time (42704 for a missing config) — the executor's
        // registry resolver raises the same error at use time, and
        // the stored value is the name as written.
        "default_text_search_config" => Ok(value.to_string()),
        // v2.65: PG19 check_restrict_nonsystem_relation_kind
        // (tcop/postgres.c): comma list of "view" / "foreign-table"
        // (case-insensitive); anything else fails the SET.
        "restrict_nonsystem_relation_kind" => {
            for tok in value.split(',').map(|t| t.trim()) {
                if tok.is_empty() {
                    continue;
                }
                if !tok.eq_ignore_ascii_case("view") && !tok.eq_ignore_ascii_case("foreign-table") {
                    return Err(ExecError {
                        code: "22023",
                        message: format!(
                            "invalid value for parameter \"restrict_nonsystem_relation_kind\": \"{}\"",
                            value
                        ),
                        detail: Some(format!("Unrecognized key word: \"{}\".", tok)),
                        hint: None,
                    });
                }
            }
            Ok(value.to_string())
        }
        // v1.81: PG19 validates `default_table_access_method` against
        // registered TABLE AMs at SET time (empty / unknown rejected;
        // the only table AM here is `heap`).
        "default_table_access_method" => {
            if value.is_empty() {
                return Err(ExecError {
                    detail: Some("\"default_table_access_method\" cannot be empty.".to_string()),
                    hint: None,
                    code: "22023",
                    message: format!(
                        "invalid value for parameter \"default_table_access_method\": \"{}\"",
                        value
                    ),
                });
            }
            if !value.eq_ignore_ascii_case("heap") {
                return Err(ExecError {
                    detail: Some(format!("Table access method \"{}\" does not exist.", value)),
                    hint: None,
                    code: "22023",
                    message: format!(
                        "invalid value for parameter \"default_table_access_method\": \"{}\"",
                        value
                    ),
                });
            }
            Ok("heap".to_string())
        }
        _ => Err(ExecError {
            detail: None,
            hint: None,
            code: "42704",
            message: format!("unrecognized configuration parameter \"{}\"", name),
        }),
    }
}

/// v1.07: map a generic GUC name to its `&'static str` for the GUC
/// stack (all generic GUC names are fixed string literals).
fn name_to_static(name: &str) -> &'static str {
    match name {
        "enable_seqscan" => "enable_seqscan",
        "enable_indexscan" => "enable_indexscan",
        "enable_bitmapscan" => "enable_bitmapscan",
        "enable_indexonlyscan" => "enable_indexonlyscan",
        "enable_hashagg" => "enable_hashagg",
        "enable_hashjoin" => "enable_hashjoin",
        "enable_mergejoin" => "enable_mergejoin",
        "enable_nestloop" => "enable_nestloop",
        "enable_sort" => "enable_sort",
        "enable_memoize" => "enable_memoize",
        "enable_partitionwise_join" => "enable_partitionwise_join",
        "enable_presorted_aggregate" => "enable_presorted_aggregate",
        "parallel_leader_participation" => "parallel_leader_participation",
        "enable_self_join_elimination" => "enable_self_join_elimination",
        "geqo" => "geqo",
        "extra_float_digits" => "extra_float_digits",
        "work_mem" => "work_mem",
        "geqo_threshold" => "geqo_threshold",
        "join_collapse_limit" => "join_collapse_limit",
        "from_collapse_limit" => "from_collapse_limit",
        "jit_above_cost" => "jit_above_cost",
        "parallel_setup_cost" => "parallel_setup_cost",
        "parallel_tuple_cost" => "parallel_tuple_cost",
        "min_parallel_table_scan_size" => "min_parallel_table_scan_size",
        "min_parallel_index_scan_size" => "min_parallel_index_scan_size",
        "max_parallel_workers_per_gather" => "max_parallel_workers_per_gather",
        "max_parallel_workers" => "max_parallel_workers",
        "max_worker_processes" => "max_worker_processes",
        "plan_cache_mode" => "plan_cache_mode",
        "lc_numeric" => "lc_numeric",
        "standard_conforming_strings" => "standard_conforming_strings",
        // v1.81: top missing PG19 GUCs.
        "client_min_messages" => "client_min_messages",
        "log_min_messages" => "log_min_messages",
        "icu_validation_level" => "icu_validation_level",
        "constraint_exclusion" => "constraint_exclusion",
        "debug_parallel_query" => "debug_parallel_query",
        "intervalstyle" => "intervalstyle",
        "session_replication_role" => "session_replication_role",
        "stats_fetch_consistency" => "stats_fetch_consistency",
        "track_counts" => "track_counts",
        "track_functions" => "track_functions",
        "track_activities" => "track_activities",
        "track_io_timing" => "track_io_timing",
        "track_wal_io_timing" => "track_wal_io_timing",
        "temp_buffers" => "temp_buffers",
        "wal_skip_threshold" => "wal_skip_threshold",
        "synchronous_commit" => "synchronous_commit",
        "max_locks_per_transaction" => "max_locks_per_transaction",
        "block_size" => "block_size",
        "fsync" => "fsync",
        "wal_sync_method" => "wal_sync_method",
        "allow_in_place_tablespaces" => "allow_in_place_tablespaces",
        "password_encryption" => "password_encryption",
        "datestyle" => "datestyle",
        "client_encoding" => "client_encoding",
        "row_security" => "row_security",
        "xmloption" => "xmloption",
        "xmlbinary" => "xmlbinary",
        "check_function_bodies" => "check_function_bodies",
        "enable_material" => "enable_material",
        "enable_partitionwise_aggregate" => "enable_partitionwise_aggregate",
        "enable_partition_pruning" => "enable_partition_pruning",
        "enable_incremental_sort" => "enable_incremental_sort",
        "vacuum_cost_delay" => "vacuum_cost_delay",
        "hash_mem_multiplier" => "hash_mem_multiplier",
        "maintenance_work_mem" => "maintenance_work_mem",
        "max_parallel_maintenance_workers" => "max_parallel_maintenance_workers",
        "max_stack_depth" => "max_stack_depth",
        "timezone" => "timezone",
        "search_path" => "search_path",
        "default_table_access_method" => "default_table_access_method",
        "restrict_nonsystem_relation_kind" => "restrict_nonsystem_relation_kind",
        "default_statistics_target" => "default_statistics_target",
        "lo_compat_privileges" => "lo_compat_privileges",
        _ => "unrecognized",
    }
}

/// v1.07: `SET name = value`. Only `default_transaction_read_only` is
/// honored; unknown parameters are 42704 (undefined_object), like PG.
/// v0.29: `bytea_output` (hex|escape) added.
/// v0.66: `local` (from `SET LOCAL`) makes the change
/// transaction-scoped: it reverts when the transaction ends, whether
/// committed or aborted (PG19 guc.c semantics). `SET LOCAL` outside a
/// transaction block is a 25001 error, like PG.
fn stmt_set_guc(
    session: &mut Session,
    name: &str,
    value: &SetValue,
    local: bool,
) -> Result<ExecResult, ExecError> {
    // PG19 utility.c: "SET LOCAL can only be used within a transaction
    // block".
    if local && session.txn.is_none() {
        return Err(err_25001(
            "SET LOCAL can only be used within a transaction block",
        ));
    }
    match name {
        "default_transaction_read_only" => {
            // v1.07: `SET ... TO DEFAULT` is a reset (None), like PG.
            let ro = match value {
                SetValue::Default => None,
                SetValue::Str(s) => Some(parse_bool_guc(s).ok_or_else(|| ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                })?),
            };
            push_guc_entry(session, "default_transaction_read_only", local);
            session.default_txn_read_only = ro;
            Ok(ExecResult::Command {
                tag: "SET".to_string(),
            })
        }
        "bytea_output" => {
            let v = match value {
                SetValue::Default => crate::storage::ByteaOutput::Hex,
                SetValue::Str(s) => match s.to_ascii_lowercase().as_str() {
                    "hex" => crate::storage::ByteaOutput::Hex,
                    "escape" => crate::storage::ByteaOutput::Escape,
                    _ => {
                        return Err(ExecError {
                            detail: None,
                            hint: None,
                            code: "22023",
                            message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                        });
                    }
                },
            };
            push_guc_entry(session, "bytea_output", local);
            session.bytea_output = v;
            Ok(ExecResult::Command {
                tag: "SET".to_string(),
            })
        }
        // v0.41: `default_toast_compression` is a real session GUC
        // (PG19 enum GUC): pglz or lz4; DEFAULT (and RESET) restore the
        // compiled default (pglz, like PG19). Anything else
        // is 22023, like PG.
        "default_toast_compression" => {
            let v = match value {
                SetValue::Default => crate::storage::ToastCompression::default(),
                SetValue::Str(s) => {
                    crate::storage::ToastCompression::from_name(s).ok_or_else(|| ExecError {
                        detail: None,
                        hint: None,
                        code: "22023",
                        message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                    })?
                }
            };
            push_guc_entry(session, "default_toast_compression", local);
            session.default_toast_compression = v;
            Ok(ExecResult::Command {
                tag: "SET".to_string(),
            })
        }
        // v1.07: `default_transaction_isolation` session default (PG19
        // enum GUC). `read uncommitted` folds to read committed, like PG.
        "default_transaction_isolation" => {
            let level = match value {
                SetValue::Default => None,
                SetValue::Str(s) => Some(parse_isolation_guc(s).ok_or_else(|| ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                })?),
            };
            push_guc_entry(session, "default_transaction_isolation", local);
            session.default_txn_level = level;
            Ok(ExecResult::Command {
                tag: "SET".to_string(),
            })
        }
        // v1.07: `default_transaction_deferrable` session default (PG19
        // bool GUC; not directly exercised by the regression files, but
        // SET SESSION CHARACTERISTICS can set it).
        "default_transaction_deferrable" => {
            let d = match value {
                SetValue::Default => None,
                SetValue::Str(s) => Some(parse_bool_guc(s).ok_or_else(|| ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                })?),
            };
            push_guc_entry(session, "default_transaction_deferrable", local);
            session.default_txn_deferrable = d;
            Ok(ExecResult::Command {
                tag: "SET".to_string(),
            })
        }
        // v1.07: the current-transaction characteristics as GUCs (PG19
        // routes SET TRANSACTION through SetPGVariable on these).
        "transaction_isolation" => {
            let level = match value {
                SetValue::Default => None,
                SetValue::Str(s) => Some(parse_isolation_guc(s).ok_or_else(|| ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                })?),
            };
            stmt_set_transaction(session, level, None, None, None, local)
        }
        "transaction_read_only" => {
            let ro = match value {
                SetValue::Default => None,
                SetValue::Str(s) => Some(parse_bool_guc(s).ok_or_else(|| ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                })?),
            };
            stmt_set_transaction(session, None, ro, None, None, local)
        }
        "transaction_deferrable" => {
            let d = match value {
                SetValue::Default => None,
                SetValue::Str(s) => Some(parse_bool_guc(s).ok_or_else(|| ExecError {
                    detail: None,
                    hint: None,
                    code: "22023",
                    message: format!("invalid value for parameter \"{}\": \"{}\"", name, s),
                })?),
            };
            stmt_set_transaction(session, None, None, d, None, local)
        }
        // v2.34: read-only (PGC_INTERNAL) GUCs are checked BEFORE
        // the generic arm: block_size is a known generic name (so
        // SHOW works) but SET on it is 55P02 like server_version.
        "server_version" | "server_version_num" | "block_size"
            if matches!(value, SetValue::Str(_)) =>
        {
            Err(ExecError {
                detail: None,
                hint: None,
                code: "55P02",
                message: format!("parameter \"{}\" cannot be changed", name),
            })
        }
        // v1.07: validated-but-unmodeled GUCs (planner knobs,
        // `extra_float_digits`, `work_mem`, ...): PG19-validated and
        // stored; RESET restores the compiled default. `SET ... TO
        // DEFAULT` is a reset, like PG.
        _ if is_generic_guc(name) || is_custom_guc(name) => {
            if is_custom_guc(name) {
                if let Some(e) = custom_guc_set_error(name) {
                    return Err(e);
                }
            }
            match value {
                SetValue::Default => {
                    push_guc_entry(session, guc_stack_name(name), local);
                    session.gucs.remove(name);
                }
                SetValue::Str(s) => {
                    let canon = validate_generic_guc(name, s)?;
                    push_guc_entry(session, guc_stack_name(name), local);
                    session.gucs.insert(name.to_string(), canon);
                }
            }
            Ok(ExecResult::Command {
                tag: "SET".to_string(),
            })
        }
        // v0.68: read-only (PGC_INTERNAL, PG19 guc.c) GUCs are known
        // parameters, so SET on them is 55P02
        // ERRCODE_CANT_CHANGE_RUNTIME_PARAM (`parameter "x" cannot be
        // changed`), not 42704.
        "server_version" | "server_version_num" | "block_size" => Err(ExecError {
            detail: None,
            hint: None,
            code: "55P02",
            message: format!("parameter \"{}\" cannot be changed", name),
        }),
        // v1.07: generic GUCs reset to their compiled default.
        _ if is_generic_guc(name)
            || (is_custom_guc(name) && custom_guc_recognized(session, name)) =>
        {
            push_guc_entry(session, guc_stack_name(name), false);
            session.gucs.remove(name);
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        _ => Err(ExecError {
            detail: None,
            hint: None,
            code: "42704",
            message: format!("unrecognized configuration parameter \"{}\"", name),
        }),
    }
}

/// v1.81: PG19's canonical GUC display names (`SHOW` column header).
/// Most GUCs are already lowercase; these three are not.
fn guc_display_name(name: &str) -> &str {
    match name {
        "datestyle" => "DateStyle",
        "intervalstyle" => "IntervalStyle",
        "timezone" => "TimeZone",
        _ => name,
    }
}

/// v0.17: `SHOW name` — one row, one text column named for the
/// parameter, like PG.
fn stmt_show_guc(session: &Session, name: &str) -> Result<ExecResult, ExecError> {
    match guc_value(session, name) {
        Some(v) => Ok(ExecResult::Select {
            columns: vec![(guc_display_name(name).to_string(), ColType::Text)],
            rows: vec![Row::new(vec![Value::text(v)])],
        }),
        None => Err(ExecError {
            detail: None,
            hint: None,
            code: "42704",
            message: format!("unrecognized configuration parameter \"{}\"", name),
        }),
    }
}

/// v0.17: `RESET name` / `RESET ALL` (tag "RESET", like PG). Session
/// transaction characteristics are not GUCs and survive RESET ALL.
/// v0.29: `bytea_output` resets to hex.
/// v0.41: `default_toast_compression` resets to the compiled default
/// (lz4, like a PG19 LZ4 build).
/// v0.66: RESET inside a transaction pushes a stack entry, like SET —
/// a RESET in an aborted transaction reverts to the pre-transaction
/// value (PG19).
/// v1.07: `RESET transaction_isolation/read_only/deferrable` is 0A000
/// (GUC_NO_RESET in PG19: "parameter ... cannot be reset");
/// `RESET role` restores the session user.
fn stmt_reset_guc(session: &mut Session, name: &str) -> Result<ExecResult, ExecError> {
    match name {
        "all" => {
            // PG's RESET ALL is a session-scoped reset of every GUC to
            // its default; record each stateful GUC so an abort
            // restores the pre-transaction values.
            push_guc_entry(session, "default_transaction_read_only", false);
            push_guc_entry(session, "bytea_output", false);
            push_guc_entry(session, "default_toast_compression", false);
            push_guc_entry(session, "default_transaction_isolation", false);
            push_guc_entry(session, "default_transaction_deferrable", false);
            push_guc_entry(session, "role", false);
            session.default_txn_read_only = None;
            session.bytea_output = crate::storage::ByteaOutput::Hex;
            session.default_toast_compression = crate::storage::ToastCompression::default();
            session.default_txn_level = None;
            session.default_txn_deferrable = None;
            session.role = session.session_user.clone();
            // v1.07: generic GUCs reset to their compiled defaults.
            // (PG19's RESET ALL skips GUC_NO_RESET ones; the
            // transaction_* GUCs are not resettable anyway.)
            let names: Vec<String> = session.gucs.keys().cloned().collect();
            for n in &names {
                push_guc_entry(session, name_to_static(n), false);
            }
            session.gucs.clear();
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        "default_transaction_read_only" => {
            push_guc_entry(session, "default_transaction_read_only", false);
            session.default_txn_read_only = None;
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        // v1.07: `default_transaction_isolation` resets to the
        // compiled default (read committed).
        "default_transaction_isolation" => {
            push_guc_entry(session, "default_transaction_isolation", false);
            session.default_txn_level = None;
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        // v1.07: `default_transaction_deferrable` resets to not set.
        "default_transaction_deferrable" => {
            push_guc_entry(session, "default_transaction_deferrable", false);
            session.default_txn_deferrable = None;
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        // v1.07: the current-transaction GUCs cannot be reset (PG19
        // GUC_NO_RESET).
        "transaction_isolation" | "transaction_read_only" | "transaction_deferrable" => {
            Err(ExecError {
                detail: None,
                hint: None,
                code: "0A000",
                message: format!("parameter \"{}\" cannot be reset", name),
            })
        }
        // v1.07: RESET ROLE restores the session user (PG19).
        "role" => {
            push_guc_entry(session, "role", false);
            session.role = session.session_user.clone();
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        // v1.95: RESET SESSION AUTHORIZATION restores the
        // authenticated user as both session user and current role.
        "session_authorization" => {
            push_guc_entry(session, "session_authorization", false);
            session.session_user = session.auth_user.clone();
            session.role = session.auth_user.clone();
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        "bytea_output" => {
            push_guc_entry(session, "bytea_output", false);
            session.bytea_output = crate::storage::ByteaOutput::Hex;
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        // v0.41: `default_toast_compression` resets to the compiled
        // default (pglz), like PG.
        "default_toast_compression" => {
            push_guc_entry(session, "default_toast_compression", false);
            session.default_toast_compression = crate::storage::ToastCompression::default();
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        // v0.68: RESET on a read-only GUC is 55P02 too — PG19's
        // set_config_option context check fires for every action.
        "server_version" | "server_version_num" | "block_size" => Err(ExecError {
            detail: None,
            hint: None,
            code: "55P02",
            message: format!("parameter \"{}\" cannot be changed", name),
        }),
        // v1.07: generic GUCs reset to their compiled default.
        _ if is_generic_guc(name)
            || (is_custom_guc(name) && custom_guc_recognized(session, name)) =>
        {
            push_guc_entry(session, guc_stack_name(name), false);
            session.gucs.remove(name);
            Ok(ExecResult::Command {
                tag: "RESET".to_string(),
            })
        }
        _ => Err(ExecError {
            detail: None,
            hint: None,
            code: "42704",
            message: format!("unrecognized configuration parameter \"{}\"", name),
        }),
    }
}

/// v0.74: resolve SQL-level `EXECUTE name (args)` to the stored prepared
/// statement with `$N` bound to the evaluated argument values, ready to
/// run through the normal statement path.
fn resolve_sql_execute(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    name: &str,
    args: &[crate::sql::Expr],
) -> Result<Stmt, ExecError> {
    let prepared = session
        .sql_prepared
        .get(name)
        .cloned()
        .ok_or_else(|| ExecError {
            detail: None,
            hint: None,
            code: "26000",
            message: format!("prepared statement \"{}\" does not exist", name),
        })?;
    // v1.58: PG19 (prepare.c EvaluateParams) reports the arity
    // mismatch as 42601 with the expected/got counts in the detail.
    if !prepared.types.is_empty() && args.len() != prepared.types.len() {
        return Err(ExecError {
            detail: Some(format!(
                "Expected {} parameters but got {}.",
                prepared.types.len(),
                args.len()
            )),
            hint: None,
            code: "42601",
            message: format!(
                "wrong number of parameters for prepared statement \"{}\"",
                name
            ),
        });
    }
    // Evaluate the argument expressions under a throwaway snapshot; the
    // bound statement itself runs later under its own statement snapshot.
    let mut guard = lock_engine(engine);
    let snap = guard.take_snapshot();
    let xid = guard.begin_txn();
    let mut params: Vec<Option<crate::storage::Value>> = Vec::with_capacity(args.len());
    for a in args {
        let v = exec::eval_execute_arg(&mut guard, &snap, xid, session.sid, &session.role, a)?;
        params.push(Some(v));
    }
    guard.end_txn(xid);
    drop(guard);
    let mut stmt = prepared.stmt;
    exec::subst_params(&mut stmt, &params)?;
    Ok(stmt)
}

/// v1.99: `CREATE TABLE ... AS EXECUTE name [(args)]` — resolve the
/// prepared statement (which must be a SELECT, PG19 CreateAsStmt) and
/// substitute it as the CTAS query, like the EXPLAIN EXECUTE arm below.
fn resolve_ctas_execute(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    stmt: &Stmt,
) -> Result<Stmt, ExecError> {
    let (name, col_aliases, temp, if_not_exists, with_data, on_commit, pname, args) = match stmt {
        Stmt::CreateTableAs {
            name,
            col_aliases,
            temp,
            if_not_exists,
            with_data,
            on_commit,
            execute: Some((pname, args)),
            ..
        } => (
            name.clone(),
            col_aliases.clone(),
            *temp,
            *if_not_exists,
            *with_data,
            *on_commit,
            pname.clone(),
            args.clone(),
        ),
        _ => unreachable!("guarded by the caller"),
    };
    let resolved = resolve_sql_execute(engine, session, &pname, &args)?;
    match resolved {
        Stmt::Select(sel) => Ok(Stmt::CreateTableAs {
            name,
            col_aliases,
            select: Box::new(sel),
            temp,
            if_not_exists,
            with_data,
            on_commit,
            execute: None,
        }),
        _ => Err(ExecError {
            detail: None,
            hint: None,
            code: "42601",
            message: "prepared statement is not a SELECT".to_string(),
        }),
    }
}

/// v2.37: per-statement session context installation (datetime
/// context, float digits, row_security and replication-role
/// thread-locals, current_setting() snapshot). Extracted from
/// run_statement so the COPY protocol paths — which bypass
/// run_statement — install the same context; before this, COPY ran
/// with whatever row_security state a previous statement on the
/// connection thread had left behind.
fn install_statement_context(session: &mut Session) {
    if let Some(t) = session.txn.as_mut() {
        if t.start_micros == 0 {
            t.start_micros = crate::datetime::now_micros();
        }
    }
    // The DateStyle boot default comes from PGDATESTYLE (like real
    // PG), not the compiled "ISO, MDY" -- suites RESET datestyle
    // and expect the environment value back.
    let ds = match session.gucs.get("datestyle") {
        Some(v) => v.clone(),
        None => match std::env::var("PGDATESTYLE") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => "ISO, MDY".to_string(),
        },
    };
    let tz = guc_value(session, "timezone").unwrap_or_else(|| "America/Los_Angeles".to_string());
    let now = session.txn.as_ref().map(|t| t.start_micros).unwrap_or(0);
    crate::datetime::set_session_context(&ds, &tz, now);
    // v2.53: interval rendering follows the session IntervalStyle.
    let istyle = guc_value(session, "intervalstyle").unwrap_or_else(|| "postgres".to_string());
    crate::datetime::set_session_interval_style(&istyle);
    // v1.94: float output honors extra_float_digits (PG19
    // float.c) — suites like tstypes SET it to 0 and expect
    // the legacy %.6g float4 rendering.
    let efd: i32 = guc_value(session, "extra_float_digits")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(1);
    crate::storage::set_extra_float_digits(efd);
    // v1.95: row_security GUC for RLS evaluation (default on).
    let rs = guc_value(session, "row_security")
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "false" | "no" | "0"
            )
        })
        .unwrap_or(true);
    crate::exec::set_row_security(rs);
    // v2.19: session_replication_role for rule firing (PG19
    // fireRules ev_enabled filter; default origin).
    let repl = guc_value(session, "session_replication_role")
        .map(|v| v.trim().eq_ignore_ascii_case("replica"))
        .unwrap_or(false);
    crate::exec::set_session_replica(repl);
    crate::exec::set_session_user(&session.session_user);
    // v2.47: WHERE CURRENT OF target is per-statement; clear any
    // stale value before install_current_of runs for this statement.
    crate::exec::set_current_of_row(None);
    // v1.96: current_setting() snapshot: the session's GUC map
    // plus computed values.
    {
        let mut map: std::collections::HashMap<String, String> = session.gucs.clone();
        for n in [
            "server_version",
            "server_version_num",
            "datestyle",
            "timezone",
            "extra_float_digits",
            "row_security",
            "transaction_isolation",
            "default_transaction_isolation",
        ] {
            if let Some(v) = guc_value(session, n) {
                map.insert(n.to_string(), v);
            }
        }
        map.insert(
            "role".to_string(),
            if session.role == session.session_user {
                "none".to_string()
            } else {
                session.role.clone()
            },
        );
        map.insert(
            "session_authorization".to_string(),
            session.session_user.clone(),
        );
        crate::exec::set_current_settings(map);
    }
    // v2.55: the executor's name resolution (find_table/find_index)
    // follows the session search_path; install it next to the
    // other per-statement session context.
    crate::storage::set_search_path(guc_value(session, "search_path").as_deref());
}

fn run_statement(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    stmt: &Stmt,
) -> Result<ExecResult, ExecError> {
    // v2.29: PG19 PreventInTransactionBlock — CREATE/DROP INDEX
    // CONCURRENTLY cannot run inside a transaction block (25001).
    if session.txn.is_some() {
        match stmt {
            Stmt::CreateIndex {
                concurrently: true, ..
            } => {
                return Err(err_25001(
                    "CREATE INDEX CONCURRENTLY cannot run inside a transaction block",
                ));
            }
            Stmt::DropIndex {
                concurrently: true, ..
            } => {
                return Err(err_25001(
                    "DROP INDEX CONCURRENTLY cannot run inside a transaction block",
                ));
            }
            // v2.62: REINDEX CONCURRENTLY likewise (PG19
            // PreventInTransactionBlock).
            Stmt::Reindex {
                concurrently: true, ..
            } => {
                return Err(err_25001(
                    "REINDEX CONCURRENTLY cannot run inside a transaction block",
                ));
            }
            // v2.54: ALTER TABLE ... DETACH PARTITION CONCURRENTLY
            // is likewise barred from transaction blocks (PG19
            // PreventInTransactionBlock, 25001).
            Stmt::AlterTable { actions, .. }
                if actions.iter().any(|a| {
                    matches!(a, crate::sql::AlterAction::DetachPartition { mode: 1, .. })
                }) =>
            {
                return Err(err_25001(
                    "ALTER TABLE ... DETACH PARTITION CONCURRENTLY cannot run inside a transaction block",
                ));
            }
            _ => {}
        }
    }
    // v0.74: SQL-level EXECUTE resolves to the stored prepared
    // statement with its arguments bound, so the checks below see the
    // real statement. (PREPARE/DEALLOCATE are handled in the match.)
    // v1.58: EXPLAIN EXECUTE — resolve the inner Execute the same way
    // (PG19 ExplainExecuteQuery evaluates the EXECUTE arguments and
    // plans the prepared statement with them bound: custom-plan
    // semantics), so the planner sees a plain SELECT.
    // v1.86: install the datetime session context (DateStyle,
    // TimeZone, transaction-pinned now) for this statement. SET
    // statements run under the *previous* context and take effect
    // from the next statement, like PG. The transaction start is
    // pinned on first use inside the transaction.
    install_statement_context(session);
    let owned;
    let stmt = match stmt {
        Stmt::Execute { name, args } => {
            owned = resolve_sql_execute(engine, session, name, args)?;
            &owned
        }
        Stmt::Explain {
            stmt: inner,
            analyze,
            costs,
            opts,
        } if matches!(inner.as_ref(), Stmt::Execute { .. }) => {
            let (name, args) = match inner.as_ref() {
                Stmt::Execute { name, args } => (name.clone(), args.clone()),
                _ => unreachable!("guarded by matches! above"),
            };
            let resolved = resolve_sql_execute(engine, session, &name, &args)?;
            owned = Stmt::Explain {
                stmt: Box::new(resolved),
                analyze: *analyze,
                costs: *costs,
                opts: opts.clone(),
            };
            &owned
        }
        // v1.99: CREATE TABLE AS EXECUTE — resolve the prepared SELECT
        // before dispatch (bare and under EXPLAIN).
        Stmt::CreateTableAs {
            execute: Some(_), ..
        } => {
            owned = resolve_ctas_execute(engine, session, stmt)?;
            &owned
        }
        Stmt::Explain {
            stmt: inner,
            analyze,
            costs,
            opts,
        } if matches!(
            inner.as_ref(),
            Stmt::CreateTableAs {
                execute: Some(_),
                ..
            }
        ) =>
        {
            let resolved = resolve_ctas_execute(engine, session, inner)?;
            owned = Stmt::Explain {
                stmt: Box::new(resolved),
                analyze: *analyze,
                costs: *costs,
                opts: opts.clone(),
            };
            &owned
        }
        other => other,
    };
    if let Some(t) = &session.txn {
        if t.failed && !allowed_in_aborted(stmt) {
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "25P02",
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .to_string(),
            });
        }
    }
    // v0.17: READ ONLY enforcement (SQLSTATE 25006). Transaction and
    // session control stay usable so the mode can always be exited.
    // Like any statement error, this aborts the transaction.
    if effective_read_only(session) {
        // v0.89: temp-table awareness needs the catalog, so take the
        // engine lock briefly (the same lock run_statement would take
        // for execution anyway).
        let violation = {
            let guard = lock_engine(engine);
            read_only_violation(&guard.db, session, stmt)
        };
        if let Some(cmd) = violation {
            if let Some(t) = session.txn.as_mut() {
                t.failed = true;
            }
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "25006",
                message: format!("cannot execute {} in a read-only transaction", cmd),
            });
        }
    }
    // v2.47: WHERE CURRENT OF — validate the cursor (PG19
    // execCurrent.c) and install its row target for the executor.
    // Like any statement error, a validation failure aborts the
    // transaction.
    if let Err(e) = install_current_of(session, stmt) {
        if let Some(t) = session.txn.as_mut() {
            t.failed = true;
        }
        return Err(e);
    }
    // v0.81: capture the dispatch result so successful DDL can bump
    // the catalog epoch (invalidates sessions' parsed-AST caches).
    let result = match stmt {
        Stmt::Begin {
            level,
            read_only,
            deferrable,
        } => {
            // v0.17: statement modes win; then one-shot SET TRANSACTION
            // (cleared after use); then session defaults (SET SESSION
            // CHARACTERISTICS); otherwise PG defaults.
            let lvl = (*level)
                .or(session.next_txn_level.take())
                .or(session.default_txn_level)
                .unwrap_or(IsolationLevel::ReadCommitted);
            let ro = (*read_only)
                .or(session.next_txn_read_only.take())
                .or(session.default_txn_read_only);
            let def = (*deferrable)
                .or(session.next_txn_deferrable.take())
                .or(session.default_txn_deferrable);
            txn_begin(engine, session, lvl, ro, def)
        }
        Stmt::Commit { chain } => txn_commit(engine, wal, session, *chain),
        Stmt::Rollback { chain } => txn_rollback(engine, session, *chain),
        Stmt::Savepoint { name } => txn_savepoint(engine, session, name),
        Stmt::RollbackTo { name } => txn_rollback_to(engine, session, name),
        Stmt::Release { name } => txn_release(session, name),
        Stmt::Checkpoint { options } => txn_checkpoint(engine, wal, session, options),
        // v0.74: SQL-level PREPARE / DEALLOCATE are session-state writes
        // (the statement text was already parsed); EXECUTE is resolved
        // to the bound inner statement before the match.
        Stmt::Prepare { name, types, stmt } => {
            if session.sql_prepared.contains_key(name) {
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "42P05",
                    message: format!("prepared statement \"{}\" already exists", name),
                });
            }
            session.sql_prepared.insert(
                name.clone(),
                SqlPrepared {
                    types: types.clone(),
                    stmt: (**stmt).clone(),
                },
            );
            Ok(ExecResult::Command {
                tag: "PREPARE".to_string(),
            })
        }
        Stmt::Deallocate { name } => {
            // v1.58: PG19 (prepare.c DeallocateQuery/DropPreparedStatement)
            // raises 26000 for an unknown name; the command tag is
            // DEALLOCATE ALL when no name is given (utility.c).
            match name {
                Some(n) => {
                    if session.sql_prepared.remove(n).is_none() {
                        return Err(ExecError {
                            detail: None,
                            hint: None,
                            code: "26000",
                            message: format!("prepared statement \"{}\" does not exist", n),
                        });
                    }
                    Ok(ExecResult::Command {
                        tag: "DEALLOCATE".to_string(),
                    })
                }
                None => {
                    session.sql_prepared.clear();
                    Ok(ExecResult::Command {
                        tag: "DEALLOCATE ALL".to_string(),
                    })
                }
            }
        }
        Stmt::Execute { .. } => Err(ExecError {
            detail: None,
            hint: None,
            code: "XX000",
            message: "internal error: EXECUTE reached the executor unresolved".to_string(),
        }),
        // v0.16: SQL cursors are session-level (the cursor map lives on
        // the Session, next to the prepared statements).
        Stmt::Declare {
            name,
            query,
            with_hold,
        } => cursor_declare(session, name, query, *with_hold),
        Stmt::Fetch { name, dir } => cursor_fetch(engine, wal, session, name, dir, false),
        Stmt::Close { name } => cursor_close(session, name.as_deref()),
        Stmt::Move { name, dir } => cursor_fetch(engine, wal, session, name, dir, true),
        Stmt::Vacuum {
            table,
            table_cols,
            verbose,
            analyze,
            more_tables,
            buffer_usage_limit_kb,
            buffer_usage_overflow,
            buffer_usage_full,
            parallel,
        } => {
            // v2.44: PG19 vacuum PARALLEL validation (gram.y /
            // vacuum.c): a bare PARALLEL needs a degree; the
            // degree range is 0..=1024; FULL + workers is 0A000.
            if let Some(par) = parallel {
                match par {
                    None => {
                        return Err(ExecError {
                            detail: None,
                            hint: None,
                            code: "42601",
                            message: "parallel requires an integer value".to_string(),
                        });
                    }
                    Some(n) => {
                        if !(0..=1024).contains(n) {
                            return Err(ExecError {
                                detail: None,
                                hint: None,
                                code: "22023",
                                message: "PARALLEL option must be between 0 and 1024".to_string(),
                            });
                        }
                        if *buffer_usage_full && *n > 0 {
                            return Err(ExecError {
                                detail: None,
                                hint: None,
                                code: "0A000",
                                message: "VACUUM FULL cannot be performed in parallel".to_string(),
                            });
                        }
                    }
                }
            }
            // v2.34: PG19 vacuum.c BUFFER_USAGE_LIMIT validation.
            if *buffer_usage_overflow {
                return Err(ExecError {
                    detail: None,
                    hint: Some("Value exceeds integer range.".to_string()),
                    code: "22023",
                    message:
                        "BUFFER_USAGE_LIMIT option must be 0 or between 128 kB and 16777216 kB"
                            .to_string(),
                });
            }
            if let Some(kb) = buffer_usage_limit_kb {
                if *buffer_usage_full {
                    return Err(ExecError {
                        detail: None,
                        hint: None,
                        code: "22023",
                        message: "BUFFER_USAGE_LIMIT cannot be specified for VACUUM FULL"
                            .to_string(),
                    });
                }
                if *kb != 0 && !(128..=16777216).contains(kb) {
                    return Err(ExecError {
                        detail: None,
                        hint: None,
                        code: "22023",
                        message:
                            "BUFFER_USAGE_LIMIT option must be 0 or between 128 kB and 16777216 kB"
                                .to_string(),
                    });
                }
            }
            // v2.30: multi-table VACUUM — vacuum each named table in
            // order; the command tag comes from the last one.
            let mut all_tables: Vec<(String, Vec<String>)> = Vec::new();
            if let Some(t) = table {
                all_tables.push((t.clone(), table_cols.clone()));
            }
            all_tables.extend(more_tables.iter().cloned());
            let mut vac_notices: Vec<String> = Vec::new();
            let mut out;
            let mut any_vacuumed = all_tables.is_empty();
            if all_tables.is_empty() {
                out = txn_vacuum(engine, session, None, *verbose, &mut vac_notices)?;
            } else {
                out = txn_vacuum(
                    engine,
                    session,
                    Some(all_tables[0].0.as_str()),
                    *verbose,
                    &mut vac_notices,
                )?;
                any_vacuumed = vac_notices.is_empty();
            }
            for t in &all_tables[if all_tables.is_empty() { 0 } else { 1 }..] {
                let before = vac_notices.len();
                out = txn_vacuum(
                    engine,
                    session,
                    Some(t.0.as_str()),
                    *verbose,
                    &mut vac_notices,
                )?;
                if vac_notices.len() == before {
                    any_vacuumed = true;
                }
            }
            let vac_skipped = !any_vacuumed;
            session.pending_notices.extend(vac_notices);
            // v0.14: `VACUUM ANALYZE` also collects planner statistics.
            // v1.96: when VACUUM skipped the table (permission
            // warning), PG does not analyze it either.
            if *analyze && !vac_skipped {
                let a = Stmt::Analyze {
                    tables: all_tables.clone(),
                };
                let (_, notices) = autocommit_execute(
                    engine,
                    wal,
                    session.sid,
                    &session.role,
                    session.default_txn_read_only == Some(true),
                    session.default_toast_compression,
                    &a,
                )?;
                // v1.00: trigger RAISE NOTICE output (ANALYZE has no
                // triggers, but keep the plumbing uniform).
                session.pending_notices.extend(notices);
            }
            Ok(out)
        }
        // --- v0.17: transaction characteristics / GUCs -------------------
        Stmt::SetTransaction {
            level,
            read_only,
            deferrable,
            snapshot,
        } => stmt_set_transaction(
            session,
            *level,
            *read_only,
            *deferrable,
            snapshot.clone(),
            false,
        ),
        Stmt::SetSessionCharacteristics {
            level,
            read_only,
            deferrable,
        } => {
            // v1.07: PG19 implements this as SET of the three
            // `default_transaction_*` GUCs (transactional, like PG).
            if let Some(l) = level {
                push_guc_entry(session, "default_transaction_isolation", false);
                session.default_txn_level = Some(*l);
            }
            if let Some(ro) = read_only {
                push_guc_entry(session, "default_transaction_read_only", false);
                session.default_txn_read_only = Some(*ro);
            }
            if let Some(d) = deferrable {
                push_guc_entry(session, "default_transaction_deferrable", false);
                session.default_txn_deferrable = Some(*d);
            }
            Ok(ExecResult::Command {
                tag: "SET".to_string(),
            })
        }
        Stmt::Set { name, value, local } => {
            // v1.07: SET ROLE is the "role" GUC (PG19); it needs the
            // engine for the role-existence/membership check.
            if name == "role" {
                let target = match value {
                    SetValue::Default => None,
                    SetValue::Str(s) if s.eq_ignore_ascii_case("none") => None,
                    SetValue::Str(s) => Some(s.clone()),
                };
                stmt_set_role(engine, session, target, *local)
            } else if name == "session_authorization" {
                let target = match value {
                    SetValue::Default => None,
                    SetValue::Str(s) => Some(s.clone()),
                };
                stmt_set_session_authorization(engine, session, target, *local)
            } else {
                stmt_set_guc(session, name, value, *local)
            }
        }
        Stmt::Show { name } => stmt_show_guc(session, name),
        Stmt::Reset { name } => stmt_reset_guc(session, name),
        _ => {
            if session.txn.is_some() {
                txn_execute(engine, session, stmt)
            } else {
                match autocommit_execute(
                    engine,
                    wal,
                    session.sid,
                    &session.role,
                    session.default_txn_read_only == Some(true),
                    session.default_toast_compression,
                    stmt,
                ) {
                    Ok((r, notices)) => {
                        // v1.00: trigger RAISE NOTICE output.
                        session.pending_notices.extend(notices);
                        Ok(r)
                    }
                    Err(e) => Err(e),
                }
            }
        }
    };
    // v0.81: successful DDL bumps the catalog epoch, invalidating cached
    // parsed ASTs (they're syntactic, so this is conservative — but it
    // mirrors PG's plan-cache invalidation and keeps the cache honest if
    // parsing ever becomes catalog-sensitive).
    if result.is_ok() && stmt.is_catalog_changing() {
        engine.lock().unwrap().catalog_epoch += 1;
    }
    result
}

/// A WAL/filesystem failure becomes SQLSTATE 58000 (system_error).
fn wal_err(e: io::Error) -> ExecError {
    ExecError {
        detail: None,
        hint: None,
        code: "58000",
        message: format!("WAL write failed: {}", e),
    }
}

/// The snapshot for one statement: the transaction's fixed snapshot for
/// REPEATABLE READ / SERIALIZABLE (taken at the first data statement and
/// registered, so VACUUM cannot reap what it can see), a fresh snapshot
/// for READ COMMITTED, or a fresh snapshot with owner 0 outside a
/// transaction. Establishing the snapshot here (rather than only at
/// Execute) means Bind/Describe see the same view the statement will.
fn stmt_snapshot(engine: &mut Engine, txn: Option<&mut Txn>) -> (Snapshot, u64, IsolationLevel) {
    match txn {
        Some(t) => {
            let xid = t.xid;
            let level = t.level;
            let snap = match level {
                IsolationLevel::ReadCommitted => engine.take_snapshot(),
                _ => match t.snapshot.clone() {
                    Some(s) => s,
                    None => {
                        let s = engine.take_snapshot();
                        engine.register_snapshot(xid, s.clone());
                        t.snapshot = Some(s.clone());
                        s
                    }
                },
            };
            // v1.07: taking a snapshot marks PG19's `FirstSnapshotSet`,
            // which forbids late `SET TRANSACTION` changes.
            t.first_snapshot_set = true;
            (snap, xid, level)
        }
        None => (engine.take_snapshot(), 0, IsolationLevel::ReadCommitted),
    }
}

/// One data statement inside an explicit transaction: run under the
/// transaction's snapshot with its xid as owner. A failed statement
/// aborts the transaction (Postgres semantics); its staged writes stay
/// in the log until ROLLBACK/COMMIT undoes them.
fn txn_execute(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    stmt: &Stmt,
) -> Result<ExecResult, ExecError> {
    let mut guard = lock_engine(engine);
    let t = session
        .txn
        .as_mut()
        .expect("txn_execute called without a transaction");
    let (snap, xid, level) = stmt_snapshot(&mut guard, Some(&mut *t));
    let result = {
        let write_xid = t.write_xid();
        let mut ctx = StmtCtx {
            privs_suppressed: false,
            snap: &snap,
            own: xid,
            write_xid,
            all_xids: t.all_xids(),
            level,
            session: session.sid,
            role: &session.role,
            read_only: t.read_only == Some(true),
            default_toast_compression: session.default_toast_compression,
            notices: Vec::new(),
            writes: &mut t.writes,
        };
        let r = exec::execute(&mut *guard, &mut ctx, stmt);
        // v1.00: collect trigger RAISE NOTICE output for the client.
        let notices = std::mem::take(&mut ctx.notices);
        (r, notices)
    };
    let (result, notices) = result;
    session.pending_notices.extend(notices);
    // v0.9: sequence advances are non-transactional: on success, stage
    // their commit-time WAL markers. (On failure the in-memory advance
    // still stands, like Postgres; there is just nothing to log yet.)
    if result.is_ok() {
        let advanced = std::mem::take(&mut guard.seq_advanced);
        let mut seen = std::collections::HashSet::new();
        for name in advanced {
            if seen.insert(name.clone()) {
                t.writes.push(WriteOp::SeqAdvance { name });
            }
        }
    } else {
        guard.seq_advanced.clear();
    }
    match result {
        Ok(r) => Ok(r),
        Err(e) => {
            t.failed = true;
            Err(e)
        }
    }
}

/// Autocommit: the statement is its own transaction. It gets an xid,
/// runs under a fresh snapshot, its write set is WAL-logged and fsynced,
/// and only then the xid retires. On any failure the staged writes are
/// undone and the xid retires without a trace.
fn autocommit_execute(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    sid: u64,
    role: &str,
    // v0.17: effective read-only for this implicit transaction (from
    // `default_transaction_read_only`); gates nextval/setval.
    read_only: bool,
    // v0.41: session's `default_toast_compression` GUC.
    default_toast_compression: crate::storage::ToastCompression,
    stmt: &Stmt,
) -> Result<(ExecResult, Vec<String>), ExecError> {
    let mut guard = lock_engine(engine);
    let xid = guard.begin_txn();
    let snap = guard.take_snapshot();
    let mut writes: Vec<WriteOp> = Vec::new();
    let (result, mut notices) = {
        let mut ctx = StmtCtx {
            privs_suppressed: false,
            snap: &snap,
            own: xid,
            write_xid: xid,
            all_xids: vec![xid],
            level: IsolationLevel::ReadCommitted,
            session: sid,
            role,
            read_only,
            default_toast_compression,
            notices: Vec::new(),
            writes: &mut writes,
        };
        let r = exec::execute(&mut *guard, &mut ctx, stmt);
        // v1.00: collect trigger RAISE NOTICE output for the client.
        let notices = std::mem::take(&mut ctx.notices);
        (r, notices)
    };
    // v0.9: stage sequence-advance WAL markers on success (see
    // txn_execute for the semantics).
    if result.is_ok() {
        let advanced = std::mem::take(&mut guard.seq_advanced);
        let mut seen = std::collections::HashSet::new();
        for name in advanced {
            if seen.insert(name.clone()) {
                writes.push(WriteOp::SeqAdvance { name });
            }
        }
    } else {
        guard.seq_advanced.clear();
    }
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            undo_all(&mut guard, &[xid], &writes);
            exec::pgstat_abort(&mut guard, sid, xid);
            exec::deferred_clear(&mut guard, sid);
            retire_txn(&mut guard, xid);
            return Err(e);
        }
    };
    // v2.06: an autocommit statement is a whole transaction — fire
    // its deferred FK checks now (cascades append to `writes`).
    {
        let mut ctx = StmtCtx {
            privs_suppressed: false,
            snap: &snap,
            own: xid,
            write_xid: xid,
            all_xids: vec![xid],
            level: IsolationLevel::ReadCommitted,
            session: sid,
            role,
            read_only,
            default_toast_compression,
            notices: Vec::new(),
            writes: &mut writes,
        };
        match exec::flush_deferred_fk(&mut guard, &mut ctx, None) {
            Ok(()) => {
                // v2.09: deferred constraint triggers may RAISE
                // NOTICE at fire time; forward those notices with
                // the statement's own (previously they were dropped
                // with this throwaway ctx).
                let mut flush_notices = std::mem::take(&mut ctx.notices);
                drop(ctx);
                notices.append(&mut flush_notices);
            }
            Err(e) => {
                drop(ctx);
                undo_all(&mut guard, &[xid], &writes);
                exec::pgstat_abort(&mut guard, sid, xid);
                exec::deferred_clear(&mut guard, sid);
                retire_txn(&mut guard, xid);
                return Err(e);
            }
        }
    }
    exec::deferred_clear(&mut guard, sid);
    // Derive the WAL records, then fsync BEFORE the commit can become
    // visible: we still hold the engine lock, so no other session can
    // observe the in-memory mutation until the frame is durable.
    // A commit-time serialization conflict (e.g. a concurrent CREATE
    // TABLE of the same name won the race) aborts the statement: undo
    // the staged writes and retire the xid.
    let records = match wal::records_for_commit(&guard, xid, &writes, sid, &[xid]) {
        Ok(r) => r,
        Err(msg) => {
            undo_all(&mut guard, &[xid], &writes);
            exec::pgstat_abort(&mut guard, sid, xid);
            retire_txn(&mut guard, xid);
            auto_vacuum(&mut guard, &writes);
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "40001",
                message: format!(
                    "could not serialize access due to concurrent update: {}",
                    msg
                ),
            });
        }
    };
    // Lock order is always engine -> wal.
    if let Err(e) = lock_wal(wal).append_batch(&records) {
        undo_all(&mut guard, &[xid], &writes);
        exec::pgstat_abort(&mut guard, sid, xid);
        retire_txn(&mut guard, xid);
        auto_vacuum(&mut guard, &writes);
        return Err(wal_err(e));
    }
    // v2.34: pg_stat — the autocommit statement's counters commit
    // with it (recorded under its ephemeral xid by the DML hooks).
    exec::pgstat_commit(&mut guard, sid, xid);
    retire_txn(&mut guard, xid);
    auto_vacuum(&mut guard, &writes);
    Ok((result, notices))
}

/// Undo every op, newest first (abort / failed autocommit / WAL failure).
fn undo_all(engine: &mut Engine, owns: &[u64], writes: &[WriteOp]) {
    for op in writes.iter().rev() {
        undo_write_op(engine, owns, op);
    }
}

/// Retire `xid` and release every row lock it still holds (v0.6:
/// SELECT ... FOR UPDATE). Locks live until transaction end — commit,
/// rollback, failed autocommit, or disconnect cleanup — like Postgres.
fn retire_txn(engine: &mut Engine, xid: u64) {
    engine.end_txn(xid);
    engine.release_txn_locks(xid);
}

/// v1.21: retire the top xid and every owned sub-xid (they were registered
/// active via begin_txn for isolation).
fn retire_txn_family(engine: &mut Engine, t: &Txn) {
    for &sub in &t.owned_xids {
        engine.end_txn(sub);
    }
    retire_txn(engine, t.xid);
}

/// v2.06: retire + drop the session's deferred FK queue/modes (every
/// transaction end — commit, rollback, or commit-of-failed — clears
/// them, like PG19's after-trigger queue).
fn retire_txn_family_sid(engine: &mut Engine, t: &Txn, sid: u64) {
    retire_txn_family(engine, t);
    exec::deferred_clear(engine, sid);
}

/// Best-effort cleanup after a commit or abort: reclaim versions that are
/// dead to every snapshot. Only tables where the transaction may have
/// created dead versions (DELETE/UPDATE/DROP — never pure INSERT/CREATE)
/// are scanned, so insert-only workloads don't pay an O(table) scan per
/// commit. Never fails the statement it follows.
fn auto_vacuum(engine: &mut Engine, writes: &[WriteOp]) {
    let mut names: Vec<&str> = Vec::new();
    for op in writes {
        let name = match op {
            // Only deletes (UPDATE = delete+insert) and drops create dead
            // versions; inserts and creates never do.
            WriteOp::DeleteRow { table, .. } => table.as_str(),
            // v0.13: UPDATEs also leave a dead old version behind.
            WriteOp::UpdateRow { table, .. } => table.as_str(),
            WriteOp::DropTable { name, .. } => name.as_str(),
            // v0.9: ALTER TABLE swaps the table version; its rows may be
            // reaped too. Views/sequences create no dead row versions.
            WriteOp::AlterTable { name, .. } => name.as_str(),
            WriteOp::InsertRow { .. }
            | WriteOp::CreateTable { .. }
            | WriteOp::CreateIndex { .. }
            | WriteOp::DropIndex { .. }
            | WriteOp::CreateView { .. }
            | WriteOp::DropView { .. }
            | WriteOp::CreateSequence { .. }
            | WriteOp::DropSequence { .. }
            | WriteOp::AlterSequence { .. }
            | WriteOp::SeqAdvance { .. }
            | WriteOp::CreateRole { .. }
            | WriteOp::DropRole { .. }
            | WriteOp::AlterRole { .. }
            | WriteOp::DbAcl { .. }
            | WriteOp::DefaultAcls { .. }
            | WriteOp::FnTypeAcls { .. }
            | WriteOp::SchemaSet { .. }
            | WriteOp::ObjSchemaSet { .. }
            | WriteOp::LargeObjects { .. }
            | WriteOp::DbOwner { .. }
            | WriteOp::ViewState { .. }
            | WriteOp::ViewTriggers { .. }
            // v2.19: rule DDL likewise leaves no dead row versions.
            | WriteOp::RulesSet { .. }
            // v2.23: operator-class DDL likewise.
            | WriteOp::OpClassSet { .. }
            // v2.48: operator-family DDL likewise.
            | WriteOp::OpFamilySet { .. }
            // v0.22: temp tables are single-version; their DDL leaves
            // no dead versions to reap. Shell types likewise.
            | WriteOp::CreateTempTable { .. }
            | WriteOp::DropTempTable { .. }
            | WriteOp::AlterTempTable { .. }
            | WriteOp::CreateType { .. }
            | WriteOp::DropType { .. }
            // v0.86: function/operator DDL likewise leaves no dead row
            // versions to reap.
            | WriteOp::CreateFunction { .. }
            | WriteOp::DropFunction { .. }
            // v2.59: aggregate DDL likewise.
            | WriteOp::CreateAggregate { .. }
            | WriteOp::DropAggregate { .. }
            | WriteOp::CreateOperator { .. }
            | WriteOp::DropOperator { .. }
            // v1.38: cast DDL likewise leaves no dead row versions.
            | WriteOp::CreateCast { .. }
            // v2.02: publication DDL likewise leaves no dead row
            // versions to reap.
            | WriteOp::CreatePublication { .. }
            | WriteOp::DropPublication { .. }
            | WriteOp::AlterPublication { .. }
            // v0.87: temp index DDL leaves no dead row versions to reap.
            | WriteOp::CreateTempIndex { .. }
            | WriteOp::DropTempIndex { .. }
            // v1.05: the reltoastrelid link is a catalog field update —
            // no row versions die.
            | WriteOp::SetToastRelid { .. } => continue,
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    for name in names {
        engine.vacuum_table(name);
    }
}

/// v1.04: start PG19's implicit transaction block for a multi-statement
/// simple Query. The block covers the Query's commands and commits when
/// the Query string is exhausted (unless transaction-control statements
/// convert or end it first). Read-committed, honoring the session's
/// default read-only mode like an autocommit statement would.
fn begin_implicit_txn(engine: &Arc<Mutex<Engine>>, session: &mut Session) {
    let xid = lock_engine(engine).begin_txn();
    // v1.07: apply the one-shot next-transaction characteristics, then
    // the session defaults, like the explicit BEGIN path (PG19).
    session.txn = Some(Txn {
        xid,
        start_micros: 0,
        level: session
            .next_txn_level
            .take()
            .or(session.default_txn_level)
            .unwrap_or(IsolationLevel::ReadCommitted),
        read_only: session
            .next_txn_read_only
            .take()
            .or(session.default_txn_read_only),
        deferrable: session
            .next_txn_deferrable
            .take()
            .or(session.default_txn_deferrable),
        snapshot: None,
        first_snapshot_set: false,
        writes: Vec::new(),
        savepoints: Vec::new(),
        sub_xids: Vec::new(),
        owned_xids: Vec::new(),
        cursor_marks: Vec::new(),
        failed: false,
        implicit: true,
        guc_stack: Vec::new(),
        guc_marks: Vec::new(),
        txn_char_marks: Vec::new(),
        deferred_marks: Vec::new(),
        pgstat_marks: Vec::new(),
    });
}

/// v1.04: abort PG19's implicit transaction block after a statement
/// error: undo the staged writes, retire the xid, and leave the session
/// with no transaction (the rest of the Query string is skipped by the
/// caller). Cursors die and in-transaction GUC changes revert, exactly
/// like an aborted explicit transaction.
fn abort_implicit_txn(engine: &Arc<Mutex<Engine>>, session: &mut Session) {
    if let Some(t) = session.txn.take() {
        debug_assert!(t.implicit, "abort_implicit_txn on explicit txn");
        let mut guard = lock_engine(engine);
        undo_all(&mut guard, &t.all_xids(), &t.writes);
        exec::pgstat_abort(&mut guard, session.sid, t.xid);
        retire_txn_family_sid(&mut guard, &t, session.sid);
        auto_vacuum(&mut guard, &t.writes);
        drop(guard);
        // v0.16: every cursor dies with the aborted transaction.
        session.cursors.clear();
        crate::exec::pl_portals_clear();
        // v0.66: an aborted transaction reverts every in-transaction GUC
        // change (SET and SET LOCAL), like PG19.
        revert_guc_stack(session, t.guc_stack, false);
    }
}

/// v1.04: commit the surviving implicit block when the Query string is
/// exhausted with no explicit transaction left open. Silent (no warning)
/// — this is the normal end-of-string commit. Returns the commit outcome
/// for the caller to report if durability failed.
fn commit_implicit_txn(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
) -> Result<ExecResult, ExecError> {
    let t = session
        .txn
        .take()
        .expect("commit_implicit_txn without a txn");
    debug_assert!(t.implicit, "commit_implicit_txn on explicit txn");
    commit_taken_txn(engine, wal, session, t)
}

/// Commit (or roll back, when already failed) an already-taken
/// transaction: WAL-log and fsync the staged writes, retire the xid,
/// and run the commit-time cleanup. Shared by explicit COMMIT and the
/// v1.04 implicit-block paths. AND CHAIN handling stays with the
/// callers.
fn commit_taken_txn(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    t: Txn,
) -> Result<ExecResult, ExecError> {
    let mut guard = lock_engine(engine);
    if t.failed {
        // COMMIT of an aborted transaction rolls back (v0.3 behavior).
        undo_all(&mut guard, &t.all_xids(), &t.writes);
        exec::pgstat_abort(&mut guard, session.sid, t.xid);
        retire_txn_family_sid(&mut guard, &t, session.sid);
        auto_vacuum(&mut guard, &t.writes);
        drop(guard);
        // v0.16: every cursor dies with the aborted transaction
        // (even WITH HOLD ones — there is no committed data to hold).
        session.cursors.clear();
        crate::exec::pl_portals_clear();
        // v0.66: an aborted transaction reverts every in-transaction
        // GUC change (SET and SET LOCAL), like PG19.
        revert_guc_stack(session, t.guc_stack, false);
        return Ok(cmd("ROLLBACK"));
    }
    // v2.06: fire deferred FK checks BEFORE the WAL records are
    // derived — a fired cascade appends its writes to the log. A
    // failure aborts the transaction (PG19: an error in a deferred
    // trigger at COMMIT rolls the transaction back).
    let mut t = t;
    {
        let (snap, xid, level) = stmt_snapshot(&mut guard, Some(&mut t));
        let write_xid = t.write_xid();
        let mut ctx = StmtCtx {
            privs_suppressed: false,
            snap: &snap,
            own: xid,
            write_xid,
            all_xids: t.all_xids(),
            level,
            session: session.sid,
            role: &session.role,
            read_only: t.read_only == Some(true),
            default_toast_compression: session.default_toast_compression,
            notices: Vec::new(),
            writes: &mut t.writes,
        };
        match exec::flush_deferred_fk(&mut guard, &mut ctx, None) {
            Ok(()) => {
                // v2.09: forward deferred-trigger notices (RAISE
                // NOTICE at COMMIT) to the session's pending queue.
                let flush_notices = std::mem::take(&mut ctx.notices);
                drop(ctx);
                session.pending_notices.extend(flush_notices);
            }
            Err(e) => {
                drop(ctx);
                undo_all(&mut guard, &t.all_xids(), &t.writes);
                exec::pgstat_abort(&mut guard, session.sid, t.xid);
                retire_txn_family_sid(&mut guard, &t, session.sid);
                auto_vacuum(&mut guard, &t.writes);
                drop(guard);
                session.cursors.clear();
                crate::exec::pl_portals_clear();
                revert_guc_stack(session, t.guc_stack, false);
                return Err(e);
            }
        }
    }
    // Derive the records from the write log and make them durable BEFORE
    // the commit returns. The in-memory versions are already stamped with
    // our xid; retiring the xid (below) is what publishes them.
    // A commit-time serialization conflict aborts the transaction, like
    // Postgres: PG rolls the transaction back and ENDS it (the next
    // BEGIN starts fresh), so undo the staged writes and retire the
    // family here instead of handing back a zombie failed transaction
    // (v2.34; the deferred-FK failure path above already does this).
    let records =
        match wal::records_for_commit(&guard, t.xid, &t.writes, session.sid, &t.all_xids()) {
            Ok(r) => r,
            Err(msg) => {
                undo_all(&mut guard, &t.all_xids(), &t.writes);
                exec::pgstat_abort(&mut guard, session.sid, t.xid);
                retire_txn_family_sid(&mut guard, &t, session.sid);
                auto_vacuum(&mut guard, &t.writes);
                drop(guard);
                session.cursors.clear();
                crate::exec::pl_portals_clear();
                revert_guc_stack(session, t.guc_stack, false);
                return Err(ExecError {
                    detail: None,
                    hint: None,
                    code: "40001",
                    message: format!(
                        "could not serialize access due to concurrent update: {}",
                        msg
                    ),
                });
            }
        };
    // Lock order is always engine -> wal.
    if let Err(e) = lock_wal(wal).append_batch(&records) {
        // Not durable: the transaction cannot commit. Hand it back marked
        // failed so the client can ROLLBACK (which undoes the staged
        // writes); a COMMIT retry would be meaningless.
        let mut t = t;
        t.failed = true;
        session.txn = Some(t);
        return Err(wal_err(e));
    }
    // v2.34: pg_stat — merge the transaction's counters.
    exec::pgstat_commit(&mut guard, session.sid, t.xid);
    retire_txn_family_sid(&mut guard, &t, session.sid);
    auto_vacuum(&mut guard, &t.writes);
    // v2.49: temp-table ON COMMIT actions fire at top-level commit
    // (PG19 PreCommit_on_commit_actions), after the commit itself
    // is durable and the xid retired.
    guard.db.apply_temp_on_commit(session.sid);
    drop(guard);
    // v0.16: plain cursors die at COMMIT; WITH HOLD cursors survive.
    session.cursors.retain(|_, c| c.with_hold);
    // v2.47: survivors are now held cursors (PG19: WHERE CURRENT OF
    // against them is 24000).
    for c in session.cursors.values_mut() {
        c.held = true;
    }
    // v2.12: plpgsql portals have no WITH HOLD form; all die at COMMIT.
    crate::exec::pl_portals_clear();
    // v0.66: SET LOCAL effects end with the transaction (commit or
    // not); plain SET/RESET persist for the session, like PG19.
    revert_guc_stack(session, t.guc_stack, true);
    Ok(cmd("COMMIT"))
}

fn txn_begin(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    level: IsolationLevel,
    read_only: Option<bool>,
    deferrable: Option<bool>,
) -> Result<ExecResult, ExecError> {
    if let Some(t) = session.txn.as_mut() {
        // v1.04: BEGIN converts PG19's implicit transaction block into
        // a regular one, which may then extend past the Query string.
        // Statement options still apply, like PostgreSQL.
        if t.implicit {
            t.implicit = false;
            t.level = level;
            t.read_only = read_only;
            t.deferrable = deferrable;
            return Ok(cmd("BEGIN"));
        }
        // Postgres: WARNING "there is already a transaction in progress",
        // otherwise a no-op. No NOTICE channel in v0.5, so plain no-op.
        return Ok(cmd("BEGIN"));
    }
    let xid = lock_engine(engine).begin_txn();
    session.txn = Some(Txn {
        xid,
        start_micros: 0,
        level,
        read_only,
        deferrable,
        snapshot: None,
        first_snapshot_set: false,
        writes: Vec::new(),
        savepoints: Vec::new(),
        sub_xids: Vec::new(),
        owned_xids: Vec::new(),
        cursor_marks: Vec::new(),
        failed: false,
        implicit: false,
        // v0.66: fresh GUC stack per transaction.
        guc_stack: Vec::new(),
        guc_marks: Vec::new(),
        txn_char_marks: Vec::new(),
        deferred_marks: Vec::new(),
        pgstat_marks: Vec::new(),
    });
    Ok(cmd("BEGIN"))
}

fn txn_commit(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    chain: bool,
) -> Result<ExecResult, ExecError> {
    if session.txn.is_none() {
        // v0.89: plain COMMIT outside a transaction is PG's WARNING
        // no-op, but COMMIT AND CHAIN requires a transaction block
        // (PG19: 25001 "COMMIT AND CHAIN can only be used in transaction
        // blocks").
        if chain {
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "25001",
                message: "COMMIT AND CHAIN can only be used in transaction blocks".to_string(),
            });
        }
        return Ok(cmd("COMMIT"));
    }
    // v1.04: COMMIT inside PG19's implicit transaction block commits
    // the block but warns — the client never began a transaction. The
    // caller (handle_query) starts a fresh implicit block for the rest
    // of the Query string.
    if session.txn.as_ref().is_some_and(|t| t.implicit) {
        if chain {
            return Err(err_25001(
                "COMMIT AND CHAIN can only be used in transaction blocks",
            ));
        }
        let t = session
            .txn
            .take()
            .expect("implicit transaction checked above");
        commit_taken_txn(engine, wal, session, t)?;
        queue_warning(session, "there is no transaction in progress");
        return Ok(cmd("COMMIT"));
    }
    let t = session.txn.take().expect("transaction checked above");
    // Remember characteristics for AND CHAIN before the txn is consumed.
    let (level, read_only, deferrable) = (t.level, t.read_only, t.deferrable);
    let was_failed = t.failed;
    let out = commit_taken_txn(engine, wal, session, t)?;
    if chain {
        // AND CHAIN: immediately start a new transaction with the same
        // characteristics as the just-committed one (SQL standard).
        txn_begin(engine, session, level, read_only, deferrable)?;
        // Tag quirk, preserved from the pre-v1.04 code: on an aborted
        // transaction the reported tag is the new transaction's BEGIN;
        // otherwise the command tag stays COMMIT — PostgreSQL reports
        // the command that ran, not the implicitly started transaction.
        return Ok(if was_failed { cmd("BEGIN") } else { out });
    }
    Ok(out)
}

/// Snapshot the committed engine and truncate the WAL.
/// Refused inside a transaction block, like Postgres.
fn txn_checkpoint(
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &Session,
    options: &[(String, Option<String>)],
) -> Result<ExecResult, ExecError> {
    if session.txn.is_some() {
        return Err(err_25001(
            "CHECKPOINT cannot be executed inside a transaction block",
        ));
    }
    // v2.34: PG19 ExecCheckpoint option validation (42601).
    for (opt_name, opt_val) in options {
        if opt_name.eq_ignore_ascii_case("mode") {
            match opt_val.as_deref() {
                Some("spread") | Some("fast") => {}
                Some(v) => {
                    return Err(ExecError {
                        detail: None,
                        hint: None,
                        code: "42601",
                        message: format!(
                            "unrecognized value for CHECKPOINT option \"mode\": \"{v}\""
                        ),
                    });
                }
                None => {
                    return Err(ExecError {
                        detail: None,
                        hint: None,
                        code: "42601",
                        message: "CHECKPOINT option \"mode\" requires a parameter".to_string(),
                    });
                }
            }
        } else if opt_name.eq_ignore_ascii_case("flush_unlogged") {
            match opt_val.as_deref() {
                None | Some("true") | Some("false") | Some("on") | Some("off") | Some("yes")
                | Some("no") | Some("1") | Some("0") => {}
                Some(_) => {
                    return Err(ExecError {
                        detail: None,
                        hint: None,
                        code: "42601",
                        message: "flush_unlogged requires a Boolean value".to_string(),
                    });
                }
            }
        } else {
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "42601",
                message: format!("unrecognized CHECKPOINT option \"{opt_name}\""),
            });
        }
    }
    let mut guard = lock_engine(engine);
    lock_wal(wal).checkpoint(&guard).map_err(wal_err)?;
    // v2.34: pg_stat checkpointer counters.
    exec::record_checkpoint(&mut guard);
    Ok(cmd("CHECKPOINT"))
}

/// Explicit VACUUM. Refused inside a transaction block, like Postgres.
/// `VACUUM VERBOSE` returns one informational row per table vacuumed.
fn txn_vacuum(
    engine: &Arc<Mutex<Engine>>,
    session: &Session,
    table: Option<&str>,
    verbose: bool,
    notices: &mut Vec<String>,
) -> Result<ExecResult, ExecError> {
    if session.txn.is_some() {
        return Err(err_25001("VACUUM cannot run inside a transaction block"));
    }
    let mut guard = lock_engine(engine);
    // v0.11: VACUUM requires ownership (or superuser), like PostgreSQL.
    // The session role is the authenticated role. VACUUM runs outside
    // any transaction, so build a fresh snapshot from the live state.
    let mut vacuum_active: Vec<u64> = guard.txns.active.iter().cloned().collect();
    vacuum_active.sort_unstable();
    let snap = crate::storage::Snapshot {
        active: vacuum_active,
        next_xid: guard.txns.next_xid,
    };
    let is_owner = |db: &crate::storage::Database, snap: &crate::storage::Snapshot, name: &str| {
        db.find_table(name, snap, &[u64::MAX], session.sid)
            .map(|t| {
                t.owner == session.role
                    || crate::storage::is_superuser_snap(db, &session.role, snap, u64::MAX)
                    // v1.96: MAINTAIN privilege permits VACUUM (PG19).
                    || crate::storage::table_privs(db, &session.role, t, snap, u64::MAX)
                        & 512
                        != 0
            })
            .unwrap_or(false)
    };
    if let Some(name) = table {
        // v0.85: resolve temp tables too — `find_table` checks the
        // session's temp tables first, like ANALYZE does.
        if guard
            .db
            .find_table(name, &snap, &[u64::MAX], session.sid)
            .is_none()
        {
            return Err(ExecError {
                detail: None,
                hint: None,
                code: "42P01",
                message: format!("table \"{}\" does not exist", name),
            });
        }
        if !is_owner(&guard.db, &snap, name) {
            // v1.96: PG19 VACUUM warns and skips (no error).
            notices.push(format!(
                "permission denied to vacuum \"{}\", skipping it",
                name
            ));
            return Ok(cmd("VACUUM"));
        }
    }
    // v0.85: vacuum a temp table when the name resolves to one; otherwise
    // the permanent table.
    let vacuum_one = |guard: &mut std::sync::MutexGuard<crate::storage::Engine>,
                      sid: u64,
                      name: &str|
     -> usize {
        if let Some(n) = guard.vacuum_temp_table(sid, name) {
            return n;
        }
        guard.vacuum_table(name)
    };
    if !verbose {
        match table {
            Some(name) => {
                vacuum_one(&mut guard, session.sid, name);
                // v2.34: pg_stat vacuum stamps.
                let key = exec::rel_key(&guard.db, &snap, u64::MAX, session.sid, name);
                exec::record_vacuum(&mut guard, &key);
            }
            None => {
                // Plain VACUUM only touches tables this role owns
                // (superusers vacuum everything).
                let owned: Vec<String> = guard
                    .db
                    .tables
                    .keys()
                    .filter(|n| is_owner(&guard.db, &snap, n))
                    .cloned()
                    .collect();
                for n in owned {
                    guard.vacuum_table(&n);
                    let key = exec::rel_key(&guard.db, &snap, u64::MAX, session.sid, &n);
                    exec::record_vacuum(&mut guard, &key);
                }
            }
        }
        return Ok(cmd("VACUUM"));
    }
    let mut rows: Vec<Row> = Vec::new();
    match table {
        Some(name) => {
            let n = vacuum_one(&mut guard, session.sid, name);
            let key = exec::rel_key(&guard.db, &snap, u64::MAX, session.sid, name);
            exec::record_vacuum(&mut guard, &key);
            rows.push(Row::new(vec![Value::text(format!(
                "table \"{}\": removed {} dead row version(s)",
                name, n
            ))]));
        }
        None => {
            for (name, n) in guard.vacuum_all() {
                let key = exec::rel_key(&guard.db, &snap, u64::MAX, session.sid, &name);
                exec::record_vacuum(&mut guard, &key);
                rows.push(Row::new(vec![Value::text(format!(
                    "table \"{}\": removed {} dead row version(s)",
                    name, n
                ))]));
            }
            if rows.is_empty() {
                rows.push(Row::new(vec![Value::text("vacuum: nothing to remove")]));
            }
        }
    }
    Ok(ExecResult::Select {
        columns: vec![("vacuum".to_string(), ColType::Text)],
        rows,
    })
}

fn txn_rollback(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    chain: bool,
) -> Result<ExecResult, ExecError> {
    // v0.89: ROLLBACK AND CHAIN outside a transaction block is 25001
    // in PG19 ("ROLLBACK AND CHAIN can only be used in transaction
    // blocks"); plain ROLLBACK stays the WARNING no-op.
    if session.txn.is_none() && chain {
        return Err(err_25001(
            "ROLLBACK AND CHAIN can only be used in transaction blocks",
        ));
    }
    // v1.04: ROLLBACK inside PG19's implicit transaction block aborts
    // the block but warns — the client never began a transaction. The
    // caller (handle_query) starts a fresh implicit block for the rest
    // of the Query string.
    if session.txn.as_ref().is_some_and(|t| t.implicit) {
        if chain {
            return Err(err_25001(
                "ROLLBACK AND CHAIN can only be used in transaction blocks",
            ));
        }
        let t = session
            .txn
            .take()
            .expect("implicit transaction checked above");
        let mut guard = lock_engine(engine);
        undo_all(&mut guard, &t.all_xids(), &t.writes);
        exec::pgstat_abort(&mut guard, session.sid, t.xid);
        retire_txn_family_sid(&mut guard, &t, session.sid);
        auto_vacuum(&mut guard, &t.writes);
        drop(guard);
        // v0.16: ROLLBACK closes every cursor, including WITH HOLD ones.
        session.cursors.clear();
        crate::exec::pl_portals_clear();
        // v0.66: rollback reverts every in-transaction GUC change (SET
        // and SET LOCAL), like PG19.
        revert_guc_stack(session, t.guc_stack, false);
        queue_warning(session, "there is no transaction in progress");
        return Ok(cmd("ROLLBACK"));
    }
    // Remember characteristics for AND CHAIN before the txn is consumed.
    let chained = if let Some(t) = session.txn.take() {
        let chained = (t.level, t.read_only, t.deferrable);
        let mut guard = lock_engine(engine);
        undo_all(&mut guard, &t.all_xids(), &t.writes);
        exec::pgstat_abort(&mut guard, session.sid, t.xid);
        retire_txn_family_sid(&mut guard, &t, session.sid);
        auto_vacuum(&mut guard, &t.writes);
        // v0.16: ROLLBACK closes every cursor, including WITH HOLD ones.
        session.cursors.clear();
        crate::exec::pl_portals_clear();
        // v0.66: rollback reverts every in-transaction GUC change (SET
        // and SET LOCAL), like PG19.
        revert_guc_stack(session, t.guc_stack, false);
        Some(chained)
    } else {
        None
    };
    if chain {
        // AND CHAIN: new transaction with the same characteristics as the
        // just-rolled-back one (v0.89: chain without a transaction is
        // rejected above, so `chained` is always `Some` here). The
        // command tag stays ROLLBACK, like PostgreSQL.
        let (level, read_only, deferrable) =
            chained.expect("CHAIN without a transaction is rejected above");
        txn_begin(engine, session, level, read_only, deferrable)?;
    }
    Ok(cmd("ROLLBACK"))
}

fn txn_savepoint(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    name: &str,
) -> Result<ExecResult, ExecError> {
    match session.txn.as_mut() {
        None => Err(err_25001(
            "SAVEPOINT can only be used in transaction blocks",
        )),
        Some(t) => {
            // v1.04: savepoint commands are rejected in PG19's implicit
            // transaction block, like PostgreSQL.
            if t.implicit {
                return Err(err_25001(
                    "SAVEPOINT can only be used in transaction blocks",
                ));
            }
            // A savepoint is a position in the write log plus the current
            // row-lock count — no copies.
            let xid = t.xid;
            let mut guard = lock_engine(engine);
            // v2.06: snapshot the deferred-FK queue/modes for a
            // possible ROLLBACK TO (PG19 discards after-trigger
            // events queued inside the subtransaction).
            let dmark = exec::deferred_mark(&guard, session.sid);
            // v2.34: pg_stat xact-counter snapshot for ROLLBACK TO.
            let pmark = exec::pgstat_mark(&guard, session.sid, xid);
            let locks = guard.txn_lock_count(xid);
            // v1.21: the new savepoint scope gets its own sub-xid (PG19
            // AssignTransactionId, eager — the burn is unobservable).
            // Registered active via begin_txn so other sessions'
            // snapshots see it as in-progress (isolation).
            let sub = guard.begin_txn();
            drop(guard);
            t.savepoints.push((name.to_string(), t.writes.len(), locks));
            t.deferred_marks.push(dmark);
            t.sub_xids.push(sub);
            t.owned_xids.push(sub);
            // v0.66: a ROLLBACK TO SAVEPOINT also cancels SET/SET LOCAL
            // effects made after the savepoint (PG19).
            t.guc_marks.push(t.guc_stack.len());
            t.pgstat_marks.push(pmark);
            // v1.07: record the transaction characteristics for PG19's
            // savepoint restore (both ROLLBACK TO and RELEASE).
            t.txn_char_marks.push((t.read_only, t.level, t.deferrable));
            // v0.16: also snapshot the cursor set (v0.89: positions are
            // no longer rewound — PG19 keeps them across ROLLBACK TO).
            t.cursor_marks.push(CursorMark {
                names: session.cursors.keys().cloned().collect(),
            });
            Ok(cmd("SAVEPOINT"))
        }
    }
}

fn txn_rollback_to(
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    name: &str,
) -> Result<ExecResult, ExecError> {
    let mut guard = lock_engine(engine);
    let t = session
        .txn
        .as_mut()
        .ok_or_else(|| err_25001("ROLLBACK TO SAVEPOINT can only be used in transaction blocks"))?;
    // v1.04: savepoint commands are rejected in PG19's implicit
    // transaction block, like PostgreSQL.
    if t.implicit {
        return Err(err_25001(
            "ROLLBACK TO SAVEPOINT can only be used in transaction blocks",
        ));
    }
    let idx = t
        .savepoints
        .iter()
        .rposition(|(n, _, _)| n == name)
        .ok_or_else(|| ExecError {
            detail: None,
            hint: None,
            code: "3B001",
            message: format!("no such savepoint \"{}\"", name),
        })?;
    let to = t.savepoints[idx].1;
    let keep_locks = t.savepoints[idx].2;
    let xid = t.xid;
    // v1.21: undo must recognize versions stamped with any of the
    // transaction's xids (top or sub-xids from savepoint scopes).
    let owns = t.all_xids();
    // Undo everything staged after the savepoint, newest first. Each undo
    // is conditional on the version still being ours (see undo_write_op).
    // v0.9: sequence advances are non-transactional — they survive
    // ROLLBACK TO SAVEPOINT (like Postgres) and keep their WAL markers.
    let mut kept_seq: Vec<WriteOp> = Vec::new();
    for op in t.writes.drain(to..).rev() {
        if matches!(op, WriteOp::SeqAdvance { .. }) {
            kept_seq.push(op);
        } else {
            undo_write_op(&mut guard, &owns, &op);
        }
    }
    t.writes.extend(kept_seq.into_iter().rev());
    // v2.06: deferred FK events queued after the savepoint are
    // discarded and SET CONSTRAINTS modes restored (PG19).
    {
        let dmark = t.deferred_marks[idx].clone();
        exec::deferred_restore(&mut guard, session.sid, &dmark);
    }
    t.deferred_marks.truncate(idx + 1);
    // v2.34: pg_stat — apply the generation / dead-tuple rules
    // against the savepoint's counter snapshot (pgstat.rs).
    {
        let pmark = t.pgstat_marks[idx].clone();
        exec::pgstat_rollback_to(&mut guard, session.sid, xid, &pmark);
    }
    t.pgstat_marks.truncate(idx + 1);
    // Row locks taken after the savepoint are released, like Postgres;
    // locks from before it stay held.
    guard.release_locks_after(xid, keep_locks);
    // Savepoints established after the named one are destroyed; the named
    // one stays valid. Rolling back also recovers from an aborted txn.
    t.savepoints.truncate(idx + 1);
    // v1.21: PG19 aborts the savepoint's subtransaction and restarts it
    // with the same name — the surviving scope gets a FRESH sub-xid so
    // post-rollback writes are distinguishable from pre-rollback ones.
    // Registered active for isolation (see txn_savepoint).
    t.sub_xids.truncate(idx);
    let repl = guard.begin_txn();
    t.sub_xids.push(repl);
    t.owned_xids.push(repl);
    t.failed = false;
    // v0.66: SET/SET LOCAL effects after the savepoint are canceled,
    // newest first (PG19). The marks established after the named
    // savepoint die with it; the named mark stays valid.
    let guc_to = t.guc_marks[idx];
    let undone: Vec<GucStackEntry> = t.guc_stack.drain(guc_to..).rev().collect();
    t.guc_marks.truncate(idx + 1);
    // v1.07: PG19 restores the parent transaction's characteristics on
    // ROLLBACK TO SAVEPOINT (the TxnChars stack entries do this too;
    // the explicit mark is authoritative).
    let (mark_ro, mark_level, mark_def) = t.txn_char_marks[idx];
    t.read_only = mark_ro;
    t.level = mark_level;
    t.deferrable = mark_def;
    t.txn_char_marks.truncate(idx + 1);
    // The GUC borrow ends here (`t` is dead); restore the canceled
    // effects newest-first, like a mini-abort of the savepoint tail.
    for e in undone {
        restore_saved_guc(session, e.name, e.saved);
    }
    // v0.16: close cursors created after the savepoint (their DECLARE
    // is undone, like Postgres). v0.89: fetch positions of surviving
    // cursors are NOT rewound — PG19 keeps the portal position across
    // ROLLBACK TO SAVEPOINT (verified against the authentic
    // transactions.out: `FETCH 10 FROM c` returns rows 10-19 after the
    // rollback, not 0-9 again).
    let names = session
        .txn
        .as_ref()
        .and_then(|t| t.cursor_marks.get(idx))
        .map(|m| m.names.clone());
    if let Some(names) = names {
        session.cursors.retain(|k, _| names.contains(k));
        // v2.12: portals created after the savepoint are not in the
        // retained name set model; the registry has no savepoint
        // tracking, so a rollback-to clears it wholesale (a
        // conservative superset of PG's close-portals-after-savepoint).
        crate::exec::pl_portals_clear();
    }
    session
        .txn
        .as_mut()
        .expect("transaction checked above")
        .cursor_marks
        .truncate(idx + 1);
    Ok(cmd("ROLLBACK"))
}

fn txn_release(session: &mut Session, name: &str) -> Result<ExecResult, ExecError> {
    let t = session
        .txn
        .as_mut()
        .ok_or_else(|| err_25001("RELEASE SAVEPOINT can only be used in transaction blocks"))?;
    // v1.04: savepoint commands are rejected in PG19's implicit
    // transaction block, like PostgreSQL.
    if t.implicit {
        return Err(err_25001(
            "RELEASE SAVEPOINT can only be used in transaction blocks",
        ));
    }
    let idx = t
        .savepoints
        .iter()
        .rposition(|(n, _, _)| n == name)
        .ok_or_else(|| ExecError {
            detail: None,
            hint: None,
            code: "3B001",
            message: format!("no such savepoint \"{}\"", name),
        })?;
    // Destroys the named savepoint and all established after it.
    t.savepoints.truncate(idx);
    // v2.06: deferred-FK marks die with their savepoints; the queued
    // events themselves survive RELEASE, like PG19.
    t.deferred_marks.truncate(idx);
    // v1.21: the sub-xid scopes die with their savepoints. The rows keep
    // their stamped xmins (PG19: released subtransactions keep their xids).
    t.sub_xids.truncate(idx);
    // v0.16: cursor marks die with their savepoints.
    t.cursor_marks.truncate(idx);
    // v0.66: the GUC marks die with their savepoints too, but the
    // stacked GUC changes are NOT canceled by RELEASE (PG >= 8.3):
    // they still revert at transaction end.
    t.guc_marks.truncate(idx);
    // v2.34: pg_stat marks die with their savepoints too.
    t.pgstat_marks.truncate(idx);
    // v1.07: PG19 restores the parent transaction's characteristics on
    // RELEASE SAVEPOINT (subcommit restores XactReadOnly etc.), even
    // though the generic GUC changes survive.
    let (mark_ro, mark_level, mark_def) = t.txn_char_marks[idx];
    t.read_only = mark_ro;
    t.level = mark_level;
    t.deferrable = mark_def;
    t.txn_char_marks.truncate(idx);
    Ok(cmd("RELEASE"))
}

const ABORTED_MSG: &str =
    "current transaction is aborted, commands ignored until end of transaction block";

// ---------------------------------------------------------------------------
// Extended query protocol (v0.2)
// ---------------------------------------------------------------------------

/// Parse: statement name, query string, param OIDs. Stores the parsed AST.
fn handle_parse(
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    payload: &[u8],
) -> io::Result<()> {
    // v0.83: structural payload errors become 08P01 with the connection
    // surviving (see handle_bind).
    let parsed = parse_msg(stream, session, payload, |cur| {
        let name = Cursor::or_08p01(cur.read_cstring())?;
        let query = Cursor::or_08p01(cur.read_cstring())?;
        let ntypes = Cursor::or_08p01(cur.read_i16())?;
        if ntypes < 0 {
            return Err((
                "08P01".to_string(),
                "invalid parameter-type count".to_string(),
            ));
        }
        let mut declared_oids = Vec::with_capacity(ntypes as usize);
        for _ in 0..ntypes {
            declared_oids.push(Cursor::or_08p01(cur.read_i32())?);
        }
        Ok((name, query, declared_oids))
    })?;
    let Some((name, query, declared_oids)) = parsed else {
        return Ok(()); // 08P01 already sent
    };

    // v0.81: parsed-AST cache via `Session::cached_parse`. A hit
    // clones the cached Stmt — parameter substitution still happens
    // fresh per Bind.
    let stmt = if query.trim().is_empty() {
        None
    } else {
        match session.cached_parse(&mut engine.lock().unwrap(), &query) {
            Ok(s) => Some(s),
            Err(e) => {
                return protocol_error(
                    stream,
                    session,
                    "42601",
                    &format!("syntax error: {}", e.message),
                );
            }
        }
    };
    // Named or unnamed (''): insert replaces any previous statement,
    // so the unnamed statement is implicitly replaced by the next Parse('').
    // In a failed transaction only ROLLBACK / ROLLBACK TO / COMMIT may run.
    if session.txn.as_ref().is_some_and(|t| t.failed)
        && !stmt.as_ref().is_some_and(allowed_in_aborted)
    {
        return protocol_error(stream, session, "25P02", ABORTED_MSG);
    }
    session.stmts.insert(
        name,
        Prepared {
            stmt,
            declared_oids,
        },
    );
    MsgBuilder::new(b'1').send(stream)?; // ParseComplete
    stream.flush()?;
    Ok(())
}

/// Bind: portal name, statement name, param formats + values, result formats.
/// Type-checks/coerces text params and substitutes them into a copy of the
/// statement stored on the portal.
fn handle_bind(
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    payload: &[u8],
) -> io::Result<()> {
    // v0.83: structural payload errors become 08P01 with the connection
    // surviving (PG's pq_getmsgint raises ERRCODE_PROTOCOL_VIOLATION the
    // same way); previously a short payload killed the connection with an
    // io "message truncated" error.
    let parsed = parse_msg(stream, session, payload, |cur| {
        let portal_name = Cursor::or_08p01(cur.read_cstring())?;
        let stmt_name = Cursor::or_08p01(cur.read_cstring())?;

        let nformats = Cursor::or_08p01(cur.read_i16())?;
        if nformats < 0 {
            return Err(("08P01".to_string(), "invalid format-code count".to_string()));
        }
        let mut pformats = Vec::with_capacity(nformats as usize);
        for _ in 0..nformats {
            pformats.push(Cursor::or_08p01(cur.read_i16())?);
        }

        let nparams = Cursor::or_08p01(cur.read_i16())?;
        if nparams < 0 {
            return Err(("08P01".to_string(), "invalid parameter count".to_string()));
        }
        let mut raw: Vec<Option<Vec<u8>>> = Vec::with_capacity(nparams as usize);
        for _ in 0..nparams {
            let len = Cursor::or_08p01(cur.read_i32())?;
            if len == -1 {
                raw.push(None); // NULL
            } else if len < -1 {
                return Err(("08P01".to_string(), "invalid parameter length".to_string()));
            } else {
                raw.push(Some(Cursor::or_08p01(cur.read_bytes(len as usize))?));
            }
        }

        let nresults = Cursor::or_08p01(cur.read_i16())?;
        if nresults < 0 {
            return Err((
                "08P01".to_string(),
                "invalid result-format count".to_string(),
            ));
        }
        let mut rformats = Vec::with_capacity(nresults as usize);
        for _ in 0..nresults {
            rformats.push(Cursor::or_08p01(cur.read_i16())?);
        }
        Ok((portal_name, stmt_name, pformats, raw, rformats))
    })?;
    let Some((portal_name, stmt_name, pformats, raw, rformats)) = parsed else {
        return Ok(()); // 08P01 already sent
    };

    // PG19 (postgres.c exec_bind_message): more than one format code must
    // match the parameter count; a single code applies to all parameters.
    if pformats.len() > 1 && pformats.len() != raw.len() {
        return protocol_error(
            stream,
            session,
            "08P01",
            &format!(
                "bind message has {} parameter formats but {} parameters",
                pformats.len(),
                raw.len()
            ),
        );
    }

    let prep = match session.stmts.get(&stmt_name).cloned() {
        Some(p) => p,
        None => {
            return protocol_error(
                stream,
                session,
                "26000",
                &format!("prepared statement \"{}\" does not exist", stmt_name),
            );
        }
    };

    // In a failed transaction only ROLLBACK / ROLLBACK TO / COMMIT may run.
    if session.txn.as_ref().is_some_and(|t| t.failed)
        && !prep.stmt.as_ref().is_some_and(allowed_in_aborted)
    {
        return protocol_error(stream, session, "25P02", ABORTED_MSG);
    }

    // v0.2 supports text format (0) only, for params and results alike.
    if pformats.iter().any(|&f| f != 0) || rformats.iter().any(|&f| f != 0) {
        return protocol_error(stream, session, "0A000", "binary format not yet supported");
    }

    let stmt = match prep.stmt {
        None => {
            if !raw.is_empty() {
                return protocol_error(
                    stream,
                    session,
                    "08P01",
                    "bind message supplies parameters for an empty query",
                );
            }
            None
        }
        Some(mut s) => {
            let need = s.max_param();
            if raw.len() != need {
                return protocol_error(
                    stream,
                    session,
                    "08P01",
                    &format!(
                        "bind message supplies {} parameters, but prepared statement \"{}\" requires {}",
                        raw.len(),
                        stmt_name,
                        need
                    ),
                );
            }
            let params = {
                // Type resolution sees the session's own uncommitted data.
                let mut guard = lock_engine(engine);
                let (snap, own, _) = stmt_snapshot(&mut guard, session.txn.as_mut());
                exec::bind_params(
                    &s,
                    &prep.declared_oids,
                    &raw,
                    &guard,
                    &snap,
                    own,
                    session.sid,
                )
            };
            let params = match params {
                Ok(p) => p,
                Err(e) => return protocol_error(stream, session, e.code, &e.message),
            };
            if let Err(e) = exec::subst_params(&mut s, &params) {
                return protocol_error(stream, session, e.code, &e.message);
            }
            Some(s)
        }
    };

    session.portals.insert(
        portal_name,
        Portal {
            stmt_name,
            stmt,
            pending: None,
            done: false,
            last_tag: None,
            explain: false,
            dml_tag: None,
        },
    );
    MsgBuilder::new(b'2').send(stream)?; // BindComplete
    stream.flush()?;
    Ok(())
}

/// Describe: 'S' name → ParameterDescription + RowDescription/NoData;
/// 'P' name → RowDescription/NoData.
fn handle_describe(
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
    payload: &[u8],
) -> io::Result<()> {
    // v0.83: structural payload errors become 08P01 with the connection
    // surviving (see handle_bind).
    let parsed = parse_msg(stream, session, payload, |cur| {
        let kind = Cursor::or_08p01(cur.read_u8())?;
        let name = Cursor::or_08p01(cur.read_cstring())?;
        Ok((kind, name))
    })?;
    let Some((kind, name)) = parsed else {
        return Ok(()); // 08P01 already sent
    };

    let prep: Prepared = match kind {
        b'S' => match session.stmts.get(&name).cloned() {
            Some(p) => p,
            None => {
                return protocol_error(
                    stream,
                    session,
                    "26000",
                    &format!("prepared statement \"{}\" does not exist", name),
                );
            }
        },
        b'P' => {
            let stmt_name = match session.portals.get(&name) {
                Some(portal) => portal.stmt_name.clone(),
                None => {
                    return protocol_error(
                        stream,
                        session,
                        "34000",
                        &format!("portal \"{}\" does not exist", name),
                    );
                }
            };
            match session.stmts.get(&stmt_name).cloned() {
                Some(p) => p,
                None => {
                    return protocol_error(
                        stream,
                        session,
                        "26000",
                        &format!("prepared statement \"{}\" does not exist", stmt_name),
                    );
                }
            }
        }
        _ => {
            return protocol_error(
                stream,
                session,
                "08P01",
                "invalid describe target (expected 'S' or 'P')",
            );
        }
    };

    // In a failed transaction only ROLLBACK / ROLLBACK TO / COMMIT may run.
    if session.txn.as_ref().is_some_and(|t| t.failed)
        && !prep.stmt.as_ref().is_some_and(allowed_in_aborted)
    {
        return protocol_error(stream, session, "25P02", ABORTED_MSG);
    }

    if kind == b'S' {
        let oids: Vec<i32> = match &prep.stmt {
            None => Vec::new(),
            Some(stmt) => {
                let types = {
                    let mut guard = lock_engine(engine);
                    let (snap, own, _) = stmt_snapshot(&mut guard, session.txn.as_mut());
                    exec::resolve_param_types(
                        stmt,
                        &prep.declared_oids,
                        &guard,
                        &snap,
                        own,
                        session.sid,
                    )
                };
                match types {
                    Ok(types) => types.iter().map(|t| t.oid()).collect(),
                    Err(e) => return protocol_error(stream, session, e.code, &e.message),
                }
            }
        };
        let mut b = MsgBuilder::new(b't'); // ParameterDescription
        b.i16(oids.len() as i16);
        for oid in &oids {
            b.i32(*oid);
        }
        b.send(stream)?;
    }

    match describe_prepared(&prep, engine, session) {
        Err(e) => protocol_error(stream, session, e.code, &e.message),
        Ok(None) => {
            MsgBuilder::new(b'n').send(stream)?; // NoData
            stream.flush()?;
            Ok(())
        }
        Ok(Some(cols)) => {
            send_row_description(stream, &cols)?;
            stream.flush()?;
            Ok(())
        }
    }
}

fn describe_prepared(
    prep: &Prepared,
    engine: &Arc<Mutex<Engine>>,
    session: &mut Session,
) -> Result<Option<Vec<(String, ColType)>>, exec::ExecError> {
    match &prep.stmt {
        None => Ok(None),
        // v0.16: Describe of a FETCH returns the open cursor's row
        // description (like Postgres); MOVE returns no rows.
        Some(Stmt::Fetch { name, .. }) => match session.cursors.get(name) {
            Some(cur) => Ok(Some(cur.cols.clone())),
            None => Err(exec::ExecError {
                detail: None,
                hint: None,
                code: "34000",
                message: format!("cursor \"{}\" does not exist", name),
            }),
        },
        Some(Stmt::Move { .. }) => Ok(None),
        // v0.17: Describe of COPY returns NoData — the column formats
        // ride in the CopyInResponse/CopyOutResponse instead.
        Some(Stmt::Copy { .. }) => Ok(None),
        Some(stmt) => {
            let mut guard = lock_engine(engine);
            let (snap, own, _) = stmt_snapshot(&mut guard, session.txn.as_mut());
            exec::describe_columns(stmt, &prep.declared_oids, &guard, &snap, own, session.sid)
        }
    }
}

/// Execute: portal name, max rows (0 = all). Honors max-rows via
/// PortalSuspended; the final CommandComplete carries the total row count.
fn handle_execute(
    reader: &mut TcpStream,
    stream: &mut Writer,
    engine: &Arc<Mutex<Engine>>,
    wal: &Arc<Mutex<Wal>>,
    session: &mut Session,
    payload: &[u8],
) -> io::Result<()> {
    // v0.83: structural payload errors become 08P01 with the connection
    // surviving (see handle_bind).
    let parsed = parse_msg(stream, session, payload, |cur| {
        let portal_name = Cursor::or_08p01(cur.read_cstring())?;
        let max_rows = Cursor::or_08p01(cur.read_i32())?;
        Ok((portal_name, max_rows))
    })?;
    let Some((portal_name, max_rows)) = parsed else {
        return Ok(()); // 08P01 already sent
    };

    if !session.portals.contains_key(&portal_name) {
        return protocol_error(
            stream,
            session,
            "34000",
            &format!("portal \"{}\" does not exist", portal_name),
        );
    }
    // In a failed transaction only ROLLBACK / ROLLBACK TO / COMMIT may run.
    let blocked = {
        let portal = &session.portals[&portal_name];
        session.txn.as_ref().is_some_and(|t| t.failed)
            && !portal.stmt.as_ref().is_some_and(allowed_in_aborted)
    };
    if blocked {
        return protocol_error(stream, session, "25P02", ABORTED_MSG);
    }
    // Empty-query portal: EmptyQueryResponse every time.
    if session.portals[&portal_name].stmt.is_none() {
        MsgBuilder::new(b'I').send(stream)?;
        stream.flush()?;
        return Ok(());
    }
    // Re-executing a completed portal: replay the final tag, no rows.
    if session.portals[&portal_name].done && session.portals[&portal_name].pending.is_none() {
        let tag = session.portals[&portal_name]
            .last_tag
            .clone()
            .unwrap_or_else(|| "SELECT 0".to_string());
        MsgBuilder::new(b'C').cstr(&tag).send(stream)?;
        stream.flush()?;
        return Ok(());
    }

    // v0.17: extended-protocol COPY — bypass run_statement (which would
    // route Stmt::Copy to the executor's XX000 arm) and drive the COPY
    // sub-protocol directly, with extended-protocol error recovery.
    let copy_stmt = match &session.portals[&portal_name].stmt {
        Some(Stmt::Copy {
            table,
            columns,
            to_stdout,
            options,
            query,
        }) => Some((
            table.clone(),
            columns.clone(),
            *to_stdout,
            options.clone(),
            query.clone(),
        )),
        _ => None,
    };
    if let Some((table, columns, to_stdout, options, query)) = copy_stmt {
        return handle_copy_extended(
            reader,
            stream,
            engine,
            wal,
            session,
            &portal_name,
            &table,
            &columns,
            to_stdout,
            &options,
            &query,
        );
    }

    // First Execute: run the statement, caching SELECT rows for suspension.
    if session.portals[&portal_name].pending.is_none() {
        let stmt = session.portals[&portal_name].stmt.clone().unwrap();
        match run_statement(engine, wal, session, &stmt) {
            Err(e) => return protocol_error(stream, session, e.code, &e.message),
            Ok(ExecResult::Select { rows, .. }) => {
                session.portals.get_mut(&portal_name).unwrap().pending =
                    Some(PendingRows { rows, pos: 0 });
            }
            // EXPLAIN rows are cached like SELECT rows; only the final
            // tag differs (set when the portal completes below).
            Ok(ExecResult::Explain { rows, .. }) => {
                session.portals.get_mut(&portal_name).unwrap().pending =
                    Some(PendingRows { rows, pos: 0 });
                session.portals.get_mut(&portal_name).unwrap().explain = true;
            }
            Ok(ExecResult::Command { tag }) => {
                // v1.00: notices before the completion tag.
                drain_notices(stream, session)?;
                MsgBuilder::new(b'C').cstr(&tag).send(stream)?;
                let portal = session.portals.get_mut(&portal_name).unwrap();
                portal.done = true;
                portal.last_tag = Some(tag);
                stream.flush()?;
                return Ok(());
            }
            // v0.10: DML rows (RETURNING) are cached like SELECT rows;
            // the completion tag is the DML tag.
            Ok(ExecResult::Dml { tag, rows, .. }) => {
                let portal = session.portals.get_mut(&portal_name).unwrap();
                portal.pending = Some(PendingRows { rows, pos: 0 });
                portal.dml_tag = Some(tag);
            }
        }
    }

    // Emit up to max_rows (<= 0 means all rows).
    let completion: Option<String> = {
        let portal = session.portals.get_mut(&portal_name).unwrap();
        let pending = portal.pending.as_mut().expect("pending rows");
        let remaining = pending.rows.len() - pending.pos;
        let n = if max_rows <= 0 {
            remaining
        } else {
            std::cmp::min(max_rows as usize, remaining)
        };
        let mut row_buf = Vec::new();
        for row in pending.rows.iter().skip(pending.pos).take(n) {
            send_data_row_buf(stream, row, &mut row_buf, session.bytea_output)?;
        }
        pending.pos += n;
        if pending.pos < pending.rows.len() {
            MsgBuilder::new(b's').send(stream)?; // PortalSuspended
            None
        } else {
            let total = pending.rows.len();
            // v0.8: EXPLAIN completes with the "EXPLAIN" tag, like Postgres.
            // v0.10: DML (INSERT/UPDATE/DELETE) completes with its own tag.
            let tag = if portal.explain {
                "EXPLAIN".to_string()
            } else if let Some(t) = portal.dml_tag.clone() {
                t
            } else {
                format!("SELECT {}", total)
            };
            portal.pending = None;
            portal.done = true;
            portal.last_tag = Some(tag.clone());
            Some(tag)
        }
    };
    // v1.00: notices before the completion tag (the portal borrow has
    // ended, so session is free).
    if let Some(tag) = completion {
        drain_notices(stream, session)?;
        MsgBuilder::new(b'C').cstr(&tag).send(stream)?;
    }
    stream.flush()?;
    Ok(())
}

/// Close: 'S'/'P' + name → CloseComplete. Closing a nonexistent
/// statement/portal is silently ignored, like Postgres.
fn handle_close(stream: &mut Writer, session: &mut Session, payload: &[u8]) -> io::Result<()> {
    // v0.83: structural payload errors become 08P01 with the connection
    // surviving (see handle_bind).
    let parsed = parse_msg(stream, session, payload, |cur| {
        let kind = Cursor::or_08p01(cur.read_u8())?;
        let name = Cursor::or_08p01(cur.read_cstring())?;
        if kind != b'S' && kind != b'P' {
            return Err((
                "08P01".to_string(),
                "invalid close target (expected 'S' or 'P')".to_string(),
            ));
        }
        Ok((kind, name))
    })?;
    let Some((kind, name)) = parsed else {
        return Ok(()); // 08P01 already sent
    };
    match kind {
        b'S' => {
            session.stmts.remove(&name);
        }
        _ => {
            // b'P': kind was validated to be S or P above.
            session.portals.remove(&name);
        }
    }
    MsgBuilder::new(b'3').send(stream)?; // CloseComplete
    stream.flush()?;
    Ok(())
}

pub(crate) fn send_row_description(
    stream: &mut Writer,
    columns: &[(String, ColType)],
) -> io::Result<()> {
    let mut b = MsgBuilder::new(b'T');
    b.i16(columns.len() as i16);
    for (name, typ) in columns {
        b.cstr(name)
            .i32(0) // table OID (unknown in v0.2)
            .i16(0) // column attribute number
            .i32(typ.oid())
            .i16(-1) // type size (variable)
            .i32(-1) // type modifier
            .i16(0); // text format
    }
    b.send(stream)
}

pub(crate) fn send_data_row(
    stream: &mut Writer,
    row: &[Value],
    bytea_output: crate::storage::ByteaOutput,
) -> io::Result<()> {
    // Ordinary rows (a handful of short columns) fit well under this, so
    // the payload buffer is sized once here instead of growing by
    // doubling from Vec::new()'s 0 capacity as each field (count, then
    // per column a length prefix plus text) is appended.
    let mut b = MsgBuilder::with_capacity(b'D', 64);
    b.i16(row.len() as i16);
    for v in row {
        b.value_text(v, bytea_output);
    }
    b.send(stream)
}

/// Same wire encoding as `send_data_row`, but builds into `buf` (expected
/// empty on entry) instead of allocating a fresh payload buffer, and hands
/// `buf`'s allocation back (cleared) afterward. Callers sending many rows
/// for one result set declare `buf` once outside the row loop, so the
/// buffer's capacity is reused across rows instead of paying one
/// allocate/free cycle per row.
pub(crate) fn send_data_row_buf(
    stream: &mut Writer,
    row: &[Value],
    buf: &mut Vec<u8>,
    bytea_output: crate::storage::ByteaOutput,
) -> io::Result<()> {
    let mut b = MsgBuilder::from_payload(b'D', std::mem::take(buf));
    b.i16(row.len() as i16);
    for v in row {
        b.value_text(v, bytea_output);
    }
    let res = b.send(stream);
    *buf = b.into_payload();
    buf.clear();
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Engine;

    fn session_with_txn(level: IsolationLevel) -> (Engine, Session) {
        let mut engine = Engine::new();
        let xid = engine.begin_txn();
        let session = Session {
            sid: 4242,
            role: "postgres".to_string(),
            session_user: "postgres".to_string(),
            auth_user: "postgres".to_string(),
            gucs: HashMap::new(),
            stmts: HashMap::new(),
            portals: HashMap::new(),
            sql_prepared: HashMap::new(),
            in_error: false,
            cursors: HashMap::new(),
            default_txn_level: None,
            default_txn_read_only: None,
            default_txn_deferrable: None,
            next_txn_level: None,
            next_txn_read_only: None,
            next_txn_deferrable: None,
            bytea_output: crate::storage::ByteaOutput::default(),
            default_toast_compression: crate::storage::ToastCompression::default(),
            // v1.00: no pending notices.
            pending_notices: Vec::new(),
            pending_warnings: Vec::new(),
            // v0.81: parse cache.
            parse_cache: HashMap::new(),
            parse_cache_order: std::collections::VecDeque::new(),
            parse_cache_hits: 0,
            parse_cache_misses: 0,
            txn: Some(Txn {
                xid,
                start_micros: 0,
                level,
                read_only: None,
                deferrable: None,
                snapshot: None,
                first_snapshot_set: false,
                writes: Vec::new(),
                savepoints: Vec::new(),
                sub_xids: Vec::new(),
                owned_xids: Vec::new(),
                cursor_marks: Vec::new(),
                failed: false,
                implicit: false,
                guc_stack: Vec::new(),
                guc_marks: Vec::new(),
                txn_char_marks: Vec::new(),
                deferred_marks: Vec::new(),
                pgstat_marks: Vec::new(),
            }),
        };
        (engine, session)
    }

    #[test]
    fn rr_snapshot_pinned_at_first_use() {
        let (mut engine, mut session) = session_with_txn(IsolationLevel::RepeatableRead);
        let (s1, own1, _) = stmt_snapshot(&mut engine, session.txn.as_mut());
        // A concurrent transaction commits between the two calls...
        let other = engine.begin_txn();
        engine.end_txn(other);
        let (s2, own2, _) = stmt_snapshot(&mut engine, session.txn.as_mut());
        assert_eq!(s1.active, s2.active);
        assert_eq!(s1.next_xid, s2.next_xid);
        assert_eq!(own1, own2);
        // ...and the snapshot is registered so VACUUM respects it.
        assert!(engine.txns.snapshots.contains_key(&own1));
    }

    #[test]
    fn rc_takes_fresh_snapshot_each_time() {
        let (mut engine, mut session) = session_with_txn(IsolationLevel::ReadCommitted);
        let (s1, _, _) = stmt_snapshot(&mut engine, session.txn.as_mut());
        let other = engine.begin_txn();
        engine.end_txn(other);
        let (s2, _, _) = stmt_snapshot(&mut engine, session.txn.as_mut());
        assert!(s2.next_xid > s1.next_xid);
        // RC snapshots are ephemeral: never registered.
        assert!(engine.txns.snapshots.is_empty());
        // And the transaction itself stores none.
        assert!(session.txn.as_ref().unwrap().snapshot.is_none());
    }

    #[test]
    fn savepoint_records_write_log_position() {
        let (engine, mut session) = session_with_txn(IsolationLevel::ReadCommitted);
        let engine = Arc::new(Mutex::new(engine));
        let t = session.txn.as_mut().unwrap();
        t.writes.push(WriteOp::InsertRow {
            table: "t".into(),
            row_id: 1,
        });
        t.writes.push(WriteOp::InsertRow {
            table: "t".into(),
            row_id: 2,
        });
        txn_savepoint(&engine, &mut session, "sp1").unwrap();
        assert_eq!(
            session.txn.as_ref().unwrap().savepoints,
            vec![("sp1".to_string(), 2, 0)]
        );
    }

    #[test]
    fn undo_all_reverses_in_order() {
        let mut engine = Engine::new();
        engine.db.tables.insert(
            "t".into(),
            vec![crate::storage::Table::new(
                vec![("a".into(), ColType::Int)],
                1,
            )],
        );
        engine.txns.next_xid = 9;
        let xid = engine.begin_txn(); // xid 9
        // Simulate two staged inserts, then abort.
        let writes = vec![
            WriteOp::InsertRow {
                table: "t".into(),
                row_id: 1,
            },
            WriteOp::InsertRow {
                table: "t".into(),
                row_id: 2,
            },
        ];
        for (i, op) in writes.iter().enumerate() {
            if let WriteOp::InsertRow { row_id, .. } = op {
                engine.db.tables.get_mut("t").unwrap()[0].push_version(
                    crate::storage::RowVersion::plain(
                        *row_id,
                        Row::new(vec![Value::Int(i as i64)]),
                        xid,
                    ),
                );
            }
        }
        assert_eq!(engine.db.tables["t"][0].rows.len(), 2);
        undo_all(&mut engine, &[xid], &writes);
        assert!(engine.db.tables["t"][0].rows.is_empty());
    }

    #[test]
    fn aborted_txn_gate() {
        // Only ROLLBACK / ROLLBACK TO / COMMIT may run once failed.
        let rb = Stmt::Rollback { chain: false };
        let rbt = Stmt::RollbackTo { name: "sp".into() };
        let commit = Stmt::Commit { chain: false };
        let sel = Stmt::Checkpoint {
            options: Vec::new(),
        };
        assert!(allowed_in_aborted(&rb));
        assert!(allowed_in_aborted(&rbt));
        assert!(allowed_in_aborted(&commit));
        assert!(!allowed_in_aborted(&sel));
    }

    /// v0.12: a worker thread panicking while holding the global engine
    /// lock must not wedge the server — the helpers recover the lock.
    #[test]
    fn lock_helpers_recover_from_poison() {
        // Poison a real Arc<Mutex<Engine>> the way a panicking worker
        // thread holding the lock would.
        let engine = Arc::new(Mutex::new(Engine::new()));
        let victim = Arc::clone(&engine);
        let h = std::thread::spawn(move || {
            let _g = victim.lock().unwrap();
            panic!("simulated worker-thread panic");
        });
        assert!(h.join().is_err());
        assert!(engine.is_poisoned());
        // lock_engine recovers instead of panicking; the lock stays
        // usable afterwards (still flagged poisoned, but functional).
        {
            let _g = lock_engine(&engine);
        }
        {
            let _g = lock_engine(&engine);
        }
        assert!(engine.is_poisoned());

        // Same for the WAL lock, using a real Wal on a scratch dir.
        let dir = std::env::temp_dir().join("rg12-poison-wal-test");
        let _ = std::fs::remove_dir_all(&dir);
        let (_eng, wal_inner) = crate::wal::Wal::open(&dir).expect("wal open");
        let wal = Arc::new(Mutex::new(wal_inner));
        let victim = Arc::clone(&wal);
        let h = std::thread::spawn(move || {
            let _g = victim.lock().unwrap();
            panic!("simulated worker-thread panic");
        });
        assert!(h.join().is_err());
        assert!(wal.is_poisoned());
        {
            let _g = lock_wal(&wal);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // v0.66: SET / SET LOCAL / RESET transaction semantics (PG19 guc.c).
    // ------------------------------------------------------------------

    /// Session with no open transaction (autocommit).
    fn session_no_txn() -> Session {
        Session {
            sid: 4243,
            role: "postgres".to_string(),
            session_user: "postgres".to_string(),
            auth_user: "postgres".to_string(),
            gucs: HashMap::new(),
            stmts: HashMap::new(),
            portals: HashMap::new(),
            sql_prepared: HashMap::new(),
            in_error: false,
            txn: None,
            cursors: HashMap::new(),
            default_txn_level: None,
            default_txn_read_only: None,
            default_txn_deferrable: None,
            next_txn_level: None,
            next_txn_read_only: None,
            next_txn_deferrable: None,
            bytea_output: crate::storage::ByteaOutput::default(),
            default_toast_compression: crate::storage::ToastCompression::default(),
            // v1.00: no pending notices.
            pending_notices: Vec::new(),
            pending_warnings: Vec::new(),
            // v0.81: parse cache.
            parse_cache: HashMap::new(),
            parse_cache_order: std::collections::VecDeque::new(),
            parse_cache_hits: 0,
            parse_cache_misses: 0,
        }
    }

    fn scratch_wal(name: &str) -> Arc<Mutex<Wal>> {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let (_eng, wal_inner) = crate::wal::Wal::open(&dir).expect("wal open");
        Arc::new(Mutex::new(wal_inner))
    }

    fn show_text(session: &Session, name: &str) -> String {
        match stmt_show_guc(session, name).unwrap() {
            ExecResult::Select { rows, .. } => rows[0][0].to_text().unwrap(),
            other => panic!("SHOW returned {:?}", other),
        }
    }

    fn set(session: &mut Session, name: &str, val: &str, local: bool) {
        stmt_set_guc(session, name, &SetValue::Str(val.to_string()), local).unwrap();
    }

    #[test]
    fn v66_set_local_requires_transaction() {
        let mut session = session_no_txn();
        let err = stmt_set_guc(
            &mut session,
            "bytea_output",
            &SetValue::Str("escape".to_string()),
            true,
        )
        .unwrap_err();
        assert_eq!(err.code, "25001");
        assert_eq!(
            err.message,
            "SET LOCAL can only be used within a transaction block"
        );
        // The value is untouched.
        assert_eq!(show_text(&session, "bytea_output"), "hex");
    }

    #[test]
    fn v66_set_local_reverts_on_commit() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal("rg66-guc-commit");
        let mut session = session_no_txn();
        // A session SET persists across transactions (PG).
        set(&mut session, "bytea_output", "escape", false);
        assert_eq!(show_text(&session, "bytea_output"), "escape");

        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        set(&mut session, "bytea_output", "hex", true);
        // SHOW sees the local value inside the transaction.
        assert_eq!(show_text(&session, "bytea_output"), "hex");
        txn_commit(&engine, &wal, &mut session, false).unwrap();
        // The LOCAL value is gone; the session SET survives.
        assert_eq!(show_text(&session, "bytea_output"), "escape");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rg66-guc-commit"));
    }

    #[test]
    fn v66_set_local_reverts_on_rollback() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        assert_eq!(show_text(&session, "bytea_output"), "hex");

        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        set(&mut session, "bytea_output", "escape", true);
        assert_eq!(show_text(&session, "bytea_output"), "escape");
        txn_rollback(&engine, &mut session, false).unwrap();
        assert_eq!(show_text(&session, "bytea_output"), "hex");
    }

    #[test]
    fn v66_set_then_set_local_commit_keeps_set() {
        // PG docs: "A special case is SET followed by SET LOCAL within a
        // single transaction: ... afterwards (if the transaction is
        // committed) the SET value will take effect."
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal("rg66-guc-setlocal");
        let mut session = session_no_txn();

        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        set(&mut session, "bytea_output", "escape", false);
        set(&mut session, "bytea_output", "hex", true);
        assert_eq!(show_text(&session, "bytea_output"), "hex");
        txn_commit(&engine, &wal, &mut session, false).unwrap();
        assert_eq!(show_text(&session, "bytea_output"), "escape");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rg66-guc-setlocal"));
    }

    #[test]
    fn v66_set_in_aborted_txn_reverts() {
        // PG docs: "If SET ... is issued within a transaction that is
        // later aborted, the effects of the SET command disappear."
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();

        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        set(&mut session, "bytea_output", "escape", false);
        assert_eq!(show_text(&session, "bytea_output"), "escape");
        txn_rollback(&engine, &mut session, false).unwrap();
        assert_eq!(show_text(&session, "bytea_output"), "hex");
    }

    #[test]
    fn v66_rollback_to_savepoint_cancels_set_local() {
        // PG docs: "The effects of SET or SET LOCAL are also canceled
        // by rolling back to a savepoint that is earlier than the
        // command."
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal("rg66-guc-savepoint");
        let mut session = session_no_txn();

        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        set(&mut session, "bytea_output", "escape", true);
        txn_savepoint(&engine, &mut session, "sp1").unwrap();
        set(&mut session, "bytea_output", "hex", true);
        assert_eq!(show_text(&session, "bytea_output"), "hex");
        txn_rollback_to(&engine, &mut session, "sp1").unwrap();
        // The post-savepoint SET LOCAL is canceled; the earlier one
        // is still in effect.
        assert_eq!(show_text(&session, "bytea_output"), "escape");
        txn_commit(&engine, &wal, &mut session, false).unwrap();
        // At commit the surviving SET LOCAL reverts too.
        assert_eq!(show_text(&session, "bytea_output"), "hex");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rg66-guc-savepoint"));
    }

    #[test]
    fn v66_reset_all_in_txn_reverts_on_abort() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        set(&mut session, "bytea_output", "escape", false);
        set(&mut session, "default_toast_compression", "lz4", false);

        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        stmt_reset_guc(&mut session, "all").unwrap();
        assert_eq!(show_text(&session, "bytea_output"), "hex");
        assert_eq!(show_text(&session, "default_toast_compression"), "pglz");
        txn_rollback(&engine, &mut session, false).unwrap();
        // The pre-transaction session values are restored.
        assert_eq!(show_text(&session, "bytea_output"), "escape");
        assert_eq!(show_text(&session, "default_toast_compression"), "lz4");
    }

    #[test]
    fn v68_set_readonly_guc_is_55p02() {
        // PG19 guc.c: SET on a PGC_INTERNAL GUC is 55P02
        // ERRCODE_CANT_CHANGE_RUNTIME_PARAM, not 42704.
        let mut session = session_no_txn();
        for name in ["server_version", "server_version_num"] {
            let err = stmt_set_guc(
                &mut session,
                name,
                &SetValue::Str("bogus".to_string()),
                false,
            )
            .unwrap_err();
            assert_eq!(err.code, "55P02");
            assert_eq!(
                err.message,
                format!("parameter \"{}\" cannot be changed", name)
            );
            // SHOW still works; the value is untouched.
            assert!(!show_text(&session, name).is_empty());
        }
    }

    #[test]
    fn v68_reset_readonly_guc_is_55p02() {
        // PG19's set_config_option context check fires for RESET too.
        let mut session = session_no_txn();
        let err = stmt_reset_guc(&mut session, "server_version").unwrap_err();
        assert_eq!(err.code, "55P02");
        assert_eq!(
            err.message,
            "parameter \"server_version\" cannot be changed"
        );
        // Unknown names are still 42704.
        let err = stmt_reset_guc(&mut session, "nosuchguc").unwrap_err();
        assert_eq!(err.code, "42704");
    }

    #[test]
    fn v68_set_unknown_guc_still_42704() {
        let mut session = session_no_txn();
        let err = stmt_set_guc(
            &mut session,
            "nosuchguc",
            &SetValue::Str("1".to_string()),
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "42704");
        assert_eq!(
            err.message,
            "unrecognized configuration parameter \"nosuchguc\""
        );
    }

    // v0.81: parsed-AST cache — hits, misses, DDL invalidation, capacity.
    #[test]
    fn v81_parse_cache_hit_and_miss() {
        let mut engine = Engine::new();
        let mut session = session_no_txn();
        // First Parse: miss.
        let stmt1 = session
            .cached_parse(&mut engine, "SELECT 1")
            .expect("parses");
        assert_eq!(session.parse_cache_misses, 1);
        assert_eq!(session.parse_cache_hits, 0);
        // Second Parse of identical text: hit, same AST shape.
        let stmt2 = session
            .cached_parse(&mut engine, "SELECT 1")
            .expect("parses");
        assert_eq!(session.parse_cache_misses, 1);
        assert_eq!(session.parse_cache_hits, 1);
        assert_eq!(format!("{:?}", stmt1), format!("{:?}", stmt2));
        // Different text: miss.
        let _ = session
            .cached_parse(&mut engine, "SELECT 2")
            .expect("parses");
        assert_eq!(session.parse_cache_misses, 2);
        assert_eq!(session.parse_cache_hits, 1);
    }

    #[test]
    fn v81_parse_cache_ddl_invalidation() {
        let mut engine = Engine::new();
        let mut session = session_no_txn();
        let _ = session
            .cached_parse(&mut engine, "SELECT * FROM t")
            .expect("parses");
        assert_eq!(session.parse_cache_misses, 1);
        // DDL bumps the catalog epoch; the cached entry is stale.
        engine.catalog_epoch += 1;
        let _ = session
            .cached_parse(&mut engine, "SELECT * FROM t")
            .expect("parses");
        assert_eq!(session.parse_cache_misses, 2);
        assert_eq!(session.parse_cache_hits, 0);
    }

    #[test]
    fn v81_parse_cache_fifo_capacity() {
        let mut engine = Engine::new();
        let mut session = session_no_txn();
        // Fill beyond capacity; the cache must stay bounded.
        for i in 0..(PARSE_CACHE_CAP + 10) {
            let sql = format!("SELECT {}", i);
            session.cached_parse(&mut engine, &sql).expect("parses");
        }
        assert!(session.parse_cache.len() <= PARSE_CACHE_CAP);
        assert_eq!(session.parse_cache_order.len(), session.parse_cache.len());
        // The earliest entries were evicted.
        assert!(!session.parse_cache.contains_key("SELECT 0"));
        // A recent entry is still cached: hit.
        let hits_before = session.parse_cache_hits;
        session
            .cached_parse(&mut engine, &format!("SELECT {}", PARSE_CACHE_CAP + 9))
            .expect("parses");
        assert_eq!(session.parse_cache_hits, hits_before + 1);
    }

    #[test]
    fn v81_is_catalog_changing_ddl() {
        use crate::sql::parse_statement;
        // DDL statements bump the catalog epoch.
        for sql in [
            "CREATE TABLE t (a int)",
            "DROP TABLE t",
            "ALTER TABLE t ADD COLUMN b int",
            "CREATE VIEW v AS SELECT 1",
            "DROP VIEW v",
            "CREATE TYPE t2 AS (x int)",
            "DROP TYPE t2",
        ] {
            let stmt = parse_statement(sql).expect("parses");
            assert!(
                stmt.is_catalog_changing(),
                "{} should be catalog-changing",
                sql
            );
        }
        // Non-DDL does not.
        for sql in ["SELECT 1", "INSERT INTO t VALUES (1)", "BEGIN", "COMMIT"] {
            let stmt = parse_statement(sql).expect("parses");
            assert!(
                !stmt.is_catalog_changing(),
                "{} should not be catalog-changing",
                sql
            );
        }
    }

    // v1.04: PG19 implicit transaction block for multi-statement simple
    // Query strings.

    #[test]
    fn v104_implicit_begin_and_end_of_string_commit() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal("rg104-implicit-commit");
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        let t = session.txn.as_ref().expect("implicit txn begun");
        assert!(t.implicit, "implicit flag must be set");
        commit_implicit_txn(&engine, &wal, &mut session).expect("commits");
        assert!(session.txn.is_none(), "block ends at end of Query string");
        assert!(
            session.pending_warnings.is_empty(),
            "normal end-of-string commit is silent"
        );
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rg104-implicit-commit"));
    }

    #[test]
    fn v104_implicit_abort_clears_txn() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        abort_implicit_txn(&engine, &mut session);
        assert!(session.txn.is_none(), "aborted block leaves no txn");
    }

    #[test]
    fn v104_begin_converts_implicit_to_explicit() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        let xid = session.txn.as_ref().unwrap().xid;
        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        let t = session.txn.as_ref().expect("still in a transaction");
        assert!(!t.implicit, "BEGIN converts the implicit block");
        assert_eq!(t.xid, xid, "conversion keeps the same transaction");
    }

    #[test]
    fn v104_commit_inside_implicit_warns_and_ends_block() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal("rg104-implicit-commit-warn");
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        let out = txn_commit(&engine, &wal, &mut session, false).unwrap();
        match out {
            ExecResult::Command { tag } => assert_eq!(tag, "COMMIT"),
            other => panic!("expected COMMIT tag, got {:?}", other),
        }
        assert!(session.txn.is_none(), "in-Q COMMIT ends the block");
        assert_eq!(
            session.pending_warnings,
            vec!["there is no transaction in progress".to_string()],
            "PG19 warning is queued"
        );
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rg104-implicit-commit-warn"));
    }

    #[test]
    fn v104_rollback_inside_implicit_warns_and_ends_block() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        let out = txn_rollback(&engine, &mut session, false).unwrap();
        match out {
            ExecResult::Command { tag } => assert_eq!(tag, "ROLLBACK"),
            other => panic!("expected ROLLBACK tag, got {:?}", other),
        }
        assert!(session.txn.is_none(), "in-Q ROLLBACK ends the block");
        assert_eq!(
            session.pending_warnings,
            vec!["there is no transaction in progress".to_string()],
            "PG19 warning is queued"
        );
    }

    #[test]
    fn v104_savepoint_commands_rejected_in_implicit() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        for (name, r) in [
            ("savepoint", txn_savepoint(&engine, &mut session, "sp")),
            ("rollback-to", txn_rollback_to(&engine, &mut session, "sp")),
            ("release", txn_release(&mut session, "sp")),
        ] {
            let e = r.expect_err(&format!("{} must fail in implicit block", name));
            assert_eq!(e.code, "25001", "{} SQLSTATE", name);
        }
        assert!(
            session.txn.as_ref().is_some_and(|t| t.implicit),
            "rejected savepoint commands leave the block intact"
        );
    }

    #[test]
    fn v104_chain_in_implicit_rejected() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal("rg104-implicit-chain");
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        let e = txn_commit(&engine, &wal, &mut session, true)
            .expect_err("COMMIT AND CHAIN must fail in implicit block");
        assert_eq!(e.code, "25001");
        let e = txn_rollback(&engine, &mut session, true)
            .expect_err("ROLLBACK AND CHAIN must fail in implicit block");
        assert_eq!(e.code, "25001");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rg104-implicit-chain"));
    }

    #[test]
    fn v104_explicit_txn_has_no_implicit_behavior() {
        // Regression: ordinary explicit transactions never warn and
        // never carry the implicit flag.
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal("rg104-explicit");
        let mut session = session_no_txn();
        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        assert!(!session.txn.as_ref().unwrap().implicit);
        txn_commit(&engine, &wal, &mut session, false).unwrap();
        assert!(
            session.pending_warnings.is_empty(),
            "no warning on explicit COMMIT"
        );
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rg104-explicit"));
    }
    // v1.07: generic GUC validation (PG19-compatible).
    #[test]
    fn v107_generic_guc_validation() {
        // Booleans accept PG spellings.
        assert_eq!(
            validate_generic_guc("enable_seqscan", "off").unwrap(),
            "off"
        );
        assert_eq!(validate_generic_guc("enable_seqscan", "0").unwrap(), "off");
        assert_eq!(validate_generic_guc("enable_seqscan", "on").unwrap(), "on");
        let e = validate_generic_guc("enable_seqscan", "maybe").unwrap_err();
        assert_eq!(e.code, "22023");
        // extra_float_digits range.
        assert_eq!(
            validate_generic_guc("extra_float_digits", "-1").unwrap(),
            "-1"
        );
        let e = validate_generic_guc("extra_float_digits", "4").unwrap_err();
        assert_eq!(e.code, "22023");
        assert!(e.message.contains("-15 .. 3"));
        // work_mem minimum.
        assert_eq!(validate_generic_guc("work_mem", "64MB").unwrap(), "65536kB");
        let e = validate_generic_guc("work_mem", "32kB").unwrap_err();
        assert_eq!(e.code, "22023");
        // plan_cache_mode enum.
        assert_eq!(
            validate_generic_guc("plan_cache_mode", "force_generic_plan").unwrap(),
            "force_generic_plan"
        );
        let e = validate_generic_guc("plan_cache_mode", "sometimes").unwrap_err();
        assert_eq!(e.code, "22023");
        // standard_conforming_strings = off is 0A000.
        let e = validate_generic_guc("standard_conforming_strings", "off").unwrap_err();
        assert_eq!(e.code, "0A000");
    }

    // v1.81: top missing PG19 GUCs (full-schedule burn-down).
    #[test]
    fn v181_new_guc_validation() {
        // client_min_messages enum (+ hidden aliases).
        assert_eq!(
            validate_generic_guc("client_min_messages", "warning").unwrap(),
            "warning"
        );
        assert_eq!(
            validate_generic_guc("client_min_messages", "DEBUG1").unwrap(),
            "debug1"
        );
        assert_eq!(
            validate_generic_guc("client_min_messages", "debug").unwrap(),
            "debug2"
        );
        let e = validate_generic_guc("client_min_messages", "fatal").unwrap_err();
        assert_eq!(e.code, "22023");
        // log_min_messages accepts the server levels.
        assert_eq!(
            validate_generic_guc("log_min_messages", "panic").unwrap(),
            "panic"
        );
        // datestyle: PG19 check_datestyle, canonical form.
        assert_eq!(
            validate_generic_guc("datestyle", "Postgres, DMY").unwrap(),
            "Postgres, DMY"
        );
        assert_eq!(
            validate_generic_guc("datestyle", "iso").unwrap(),
            "ISO, MDY"
        );
        assert_eq!(
            validate_generic_guc("datestyle", "ymd").unwrap(),
            "ISO, YMD"
        );
        let e = validate_generic_guc("datestyle", "nonsense").unwrap_err();
        assert_eq!(e.code, "22023");
        let e = validate_generic_guc("datestyle", "ISO, MDY, YMD").unwrap_err();
        assert_eq!(e.code, "22023");
        // intervalstyle enum.
        assert_eq!(
            validate_generic_guc("intervalstyle", "sql_standard").unwrap(),
            "sql_standard"
        );
        let e = validate_generic_guc("intervalstyle", "unix").unwrap_err();
        assert_eq!(e.code, "22023");
        // constraint_exclusion enum (+ bool aliases).
        assert_eq!(
            validate_generic_guc("constraint_exclusion", "partition").unwrap(),
            "partition"
        );
        assert_eq!(
            validate_generic_guc("constraint_exclusion", "true").unwrap(),
            "on"
        );
        // bool GUCs.
        assert_eq!(validate_generic_guc("row_security", "off").unwrap(), "off");
        assert_eq!(validate_generic_guc("enable_material", "1").unwrap(), "on");
        // real GUCs with ranges.
        assert_eq!(
            validate_generic_guc("vacuum_cost_delay", "10").unwrap(),
            "10"
        );
        let e = validate_generic_guc("vacuum_cost_delay", "-1").unwrap_err();
        assert_eq!(e.code, "22023");
        let e = validate_generic_guc("hash_mem_multiplier", "0.5").unwrap_err();
        assert_eq!(e.code, "22023");
        // int-memory GUCs.
        assert_eq!(
            validate_generic_guc("maintenance_work_mem", "64MB").unwrap(),
            "65536kB"
        );
        let e = validate_generic_guc("maintenance_work_mem", "32kB").unwrap_err();
        assert_eq!(e.code, "22023");
        // client_encoding names.
        assert_eq!(
            validate_generic_guc("client_encoding", "LATIN1").unwrap(),
            "LATIN1"
        );
        let e = validate_generic_guc("client_encoding", "BOGUS99").unwrap_err();
        assert_eq!(e.code, "22023");
        // string GUCs.
        assert_eq!(
            validate_generic_guc("search_path", "myschema, public").unwrap(),
            "myschema, public"
        );
        // compiled defaults (PG19 boot_vals).
        assert_eq!(guc_default("client_min_messages"), "notice");
        assert_eq!(guc_default("datestyle"), "ISO, MDY");
        assert_eq!(guc_default("intervalstyle"), "postgres");
        assert_eq!(guc_default("row_security"), "on");
        assert_eq!(guc_default("enable_partitionwise_aggregate"), "off");
        assert_eq!(guc_default("maintenance_work_mem"), "64MB");
        assert_eq!(guc_default("max_stack_depth"), "100kB");
        assert_eq!(guc_default("search_path"), "\"$user\", public");
        assert_eq!(guc_default("password_encryption"), "scram-sha-256");
        // message-level ranking for client_min_messages filtering.
        assert!(message_level_rank("error") > message_level_rank("warning"));
        assert!(message_level_rank("warning") > message_level_rank("notice"));
        assert!(message_level_rank("notice") > message_level_rank("log"));
        // default_table_access_method: only heap exists here.
        assert_eq!(
            validate_generic_guc("default_table_access_method", "heap").unwrap(),
            "heap"
        );
        assert_eq!(
            validate_generic_guc("default_table_access_method", "HEAP").unwrap(),
            "heap"
        );
        let e = validate_generic_guc("default_table_access_method", "").unwrap_err();
        assert_eq!(e.code, "22023");
        assert!(
            e.message.contains("cannot be empty")
                || e.detail
                    .as_deref()
                    .unwrap_or("")
                    .contains("cannot be empty")
        );
        let e = validate_generic_guc("default_table_access_method", "btree").unwrap_err();
        assert_eq!(e.code, "22023");
        assert!(e.detail.as_deref().unwrap_or("").contains("does not exist"));
    }

    // v1.07: generic GUC SET/SHOW/RESET round-trip.
    #[test]
    fn v107_generic_guc_roundtrip() {
        let mut session = session_no_txn();
        let set = |s: &mut Session, n: &str, v: &str| {
            stmt_set_guc(s, n, &SetValue::Str(v.to_string()), false).unwrap();
        };
        // Defaults.
        assert_eq!(show_text(&session, "enable_seqscan"), "on");
        assert_eq!(show_text(&session, "enable_partitionwise_join"), "off");
        assert_eq!(show_text(&session, "extra_float_digits"), "1");
        assert_eq!(show_text(&session, "work_mem"), "4MB");
        assert_eq!(show_text(&session, "plan_cache_mode"), "auto");
        // SET + SHOW.
        set(&mut session, "enable_seqscan", "off");
        assert_eq!(show_text(&session, "enable_seqscan"), "off");
        set(&mut session, "extra_float_digits", "-2");
        assert_eq!(show_text(&session, "extra_float_digits"), "-2");
        // RESET restores the default.
        stmt_reset_guc(&mut session, "enable_seqscan").unwrap();
        assert_eq!(show_text(&session, "enable_seqscan"), "on");
        stmt_reset_guc(&mut session, "extra_float_digits").unwrap();
        assert_eq!(show_text(&session, "extra_float_digits"), "1");
        // Unknown GUC is still 42704.
        let e = stmt_set_guc(
            &mut session,
            "no_such_guc",
            &SetValue::Str("1".into()),
            false,
        )
        .unwrap_err();
        assert_eq!(e.code, "42704");
    }

    // v1.07: default_transaction_isolation SET/SHOW/RESET.
    #[test]
    fn v107_default_txn_isolation() {
        let mut session = session_no_txn();
        assert_eq!(
            show_text(&session, "default_transaction_isolation"),
            "read committed"
        );
        stmt_set_guc(
            &mut session,
            "default_transaction_isolation",
            &SetValue::Str("serializable".into()),
            false,
        )
        .unwrap();
        assert_eq!(
            show_text(&session, "default_transaction_isolation"),
            "serializable"
        );
        stmt_reset_guc(&mut session, "default_transaction_isolation").unwrap();
        assert_eq!(
            show_text(&session, "default_transaction_isolation"),
            "read committed"
        );
        let e = stmt_set_guc(
            &mut session,
            "default_transaction_isolation",
            &SetValue::Str("chaos".into()),
            false,
        )
        .unwrap_err();
        assert_eq!(e.code, "22023");
    }

    // v1.07: RESET of current-transaction GUCs is 0A000.
    #[test]
    fn v107_reset_current_txn_guc_is_0a000() {
        let mut session = session_no_txn();
        for name in [
            "transaction_isolation",
            "transaction_read_only",
            "transaction_deferrable",
        ] {
            let e = stmt_reset_guc(&mut session, name).unwrap_err();
            assert_eq!(e.code, "0A000", "{}", name);
        }
    }

    // v1.07: SET TRANSACTION checks (25001) inside a transaction.
    #[test]
    fn v107_set_transaction_checks() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        // Isolation change before any snapshot is fine.
        stmt_set_transaction(
            &mut session,
            Some(IsolationLevel::Serializable),
            None,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            session.txn.as_ref().unwrap().level,
            IsolationLevel::Serializable
        );
        // Simulate a snapshot having been taken.
        session.txn.as_mut().unwrap().first_snapshot_set = true;
        // Isolation change after first snapshot: 25001.
        let e = stmt_set_transaction(
            &mut session,
            Some(IsolationLevel::ReadCommitted),
            None,
            None,
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(e.code, "25001");
        // read-write after a read-only transaction has taken a snapshot: 25001.
        session.txn.as_mut().unwrap().read_only = Some(true);
        let e =
            stmt_set_transaction(&mut session, None, Some(false), None, None, false).unwrap_err();
        assert_eq!(e.code, "25001");
        assert!(e.message.contains("before any query"));
    }

    // v1.07: SET TRANSACTION SNAPSHOT identifier validation.
    #[test]
    fn v107_set_transaction_snapshot_validation() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        // Outside a transaction: succeeds (PG warns).
        stmt_set_transaction(&mut session, None, None, None, Some("0003".into()), false).unwrap();
        txn_begin(
            &engine,
            &mut session,
            IsolationLevel::ReadCommitted,
            None,
            None,
        )
        .unwrap();
        // Bad characters: 22023.
        let e = stmt_set_transaction(&mut session, None, None, None, Some("abc".into()), false)
            .unwrap_err();
        assert_eq!(e.code, "22023");
        // Well-formed but unknown: 42704.
        let e = stmt_set_transaction(
            &mut session,
            None,
            None,
            None,
            Some("0003-A1".into()),
            false,
        )
        .unwrap_err();
        assert_eq!(e.code, "42704");
    }

    // v1.07: SET ROLE / RESET ROLE.
    #[test]
    fn v107_set_reset_role() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let mut session = session_no_txn();
        // session_user is postgres (superuser); SET ROLE to an unknown role: 42704.
        let e = stmt_set_role(&engine, &mut session, Some("nosuchrole".into()), false).unwrap_err();
        assert_eq!(e.code, "42704");
        // RESET ROLE restores the session user.
        session.role = "someone".to_string();
        stmt_set_role(&engine, &mut session, None, false).unwrap();
        assert_eq!(session.role, "postgres");
        assert_eq!(show_text(&session, "role"), "postgres");
        assert_eq!(show_text(&session, "session_user"), "postgres");
    }

    // v1.95: SET SESSION AUTHORIZATION — the permission test keys off
    // the AUTHENTICATED user (PG19 variable.c), so a superuser-authenticated
    // session can switch repeatedly without RESET in between; RESET
    // restores the authenticated user.
    #[test]
    fn v195_set_session_authorization() {
        let engine = Arc::new(Mutex::new(Engine::new()));
        {
            let mut guard = engine.lock().unwrap();
            // Bootstrap-visible roles (created_xmin 0), like the
            // production state after CREATE USER commits.
            for r in ["alice", "bob"] {
                guard
                    .db
                    .roles
                    .entry(r.to_string())
                    .or_default()
                    .push(crate::storage::Role {
                        name: r.to_string(),
                        password: None,
                        can_login: true,
                        superuser: false,
                        bypassrls: false,
                        inherit: true,
                        createrole: false,
                        createdb: false,
                        replication: false,
                        connlimit: -1,
                        memberships: Vec::new(),
                        valid_until: None,
                        created_xmin: 0,
                        dropped_xmax: 0,
                    });
            }
        }
        let mut session = session_no_txn();
        // Unknown role: 42704.
        let e =
            stmt_set_session_authorization(&engine, &mut session, Some("nosuchrole".into()), false)
                .unwrap_err();
        assert_eq!(e.code, "42704");
        // Superuser-authenticated: switch alice -> bob directly.
        stmt_set_session_authorization(&engine, &mut session, Some("alice".into()), false).unwrap();
        assert_eq!(session.session_user, "alice");
        assert_eq!(session.role, "alice");
        stmt_set_session_authorization(&engine, &mut session, Some("bob".into()), false).unwrap();
        assert_eq!(session.session_user, "bob");
        // RESET (None) restores the authenticated user.
        stmt_set_session_authorization(&engine, &mut session, None, false).unwrap();
        assert_eq!(session.session_user, "postgres");
        assert_eq!(session.role, "postgres");
        // A non-superuser authenticated session may not switch away.
        session.auth_user = "alice".to_string();
        session.session_user = "alice".to_string();
        session.role = "alice".to_string();
        let e = stmt_set_session_authorization(&engine, &mut session, Some("bob".into()), false)
            .unwrap_err();
        assert_eq!(e.code, "42501");
        // ... but switching to itself is fine.
        stmt_set_session_authorization(&engine, &mut session, Some("alice".into()), false).unwrap();
    }

    // ------------------------------------------------------------------
    // v1.58: SQL-level PREPARE / EXECUTE / DEALLOCATE + EXPLAIN EXECUTE.
    // PG19 grounding: prepare.c (PrepareQuery/ExecuteQuery/
    // DeallocateQuery/ExplainExecuteQuery) and tcop/utility.c tags.
    // ------------------------------------------------------------------

    fn v158_setup(tag: &str) -> (Arc<Mutex<Engine>>, Arc<Mutex<Wal>>, Session) {
        let engine = Arc::new(Mutex::new(Engine::new()));
        let wal = scratch_wal(&format!("rg158-prepare-{tag}"));
        let mut session = session_no_txn();
        begin_implicit_txn(&engine, &mut session);
        for sql in [
            "CREATE TABLE t (a int, b numeric, c text, d bool)",
            "INSERT INTO t VALUES (1, 1.5, 'one', true), (2, 2.5, 'two', false), (3, NULL, 'three', true)",
        ] {
            let stmt = crate::sql::parse_statement(sql).expect("parses");
            run_statement(&engine, &wal, &mut session, &stmt).expect("setup");
        }
        commit_implicit_txn(&engine, &wal, &mut session).expect("commits");
        (engine, wal, session)
    }

    fn v158_run(
        engine: &Arc<Mutex<Engine>>,
        wal: &Arc<Mutex<Wal>>,
        session: &mut Session,
        sql: &str,
    ) -> Result<ExecResult, ExecError> {
        let stmt = crate::sql::parse_statement(sql).expect("parses");
        run_statement(engine, wal, session, &stmt)
    }

    /// Render every result row as a `|`-joined string of values.
    fn v158_rows(res: ExecResult) -> Vec<String> {
        match res {
            ExecResult::Select { rows, .. } => rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|v| v.to_text().unwrap_or_else(|| "NULL".to_string()))
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect(),
            other => panic!("expected Select, got {:?}", other),
        }
    }

    /// EXPLAIN plan lines as plain strings.
    fn v158_plan(res: ExecResult) -> Vec<String> {
        match res {
            ExecResult::Explain { rows, .. } => rows
                .iter()
                .map(|r| r[0].to_text().unwrap_or_default())
                .collect(),
            other => panic!("expected Explain, got {:?}", other),
        }
    }

    /// v1.58: PREPARE + EXECUTE returns exactly the rows of the
    /// equivalent direct query (result identity).
    #[test]
    fn v158_prepare_execute_result_identity() {
        let (engine, wal, mut session) = v158_setup("identity");
        v158_run(
            &engine,
            &wal,
            &mut session,
            "PREPARE q (int) AS SELECT a, c FROM t WHERE a > $1 ORDER BY a",
        )
        .expect("prepare");
        let via_execute =
            v158_rows(v158_run(&engine, &wal, &mut session, "EXECUTE q(1)").expect("execute"));
        let direct = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT a, c FROM t WHERE a > 1 ORDER BY a",
            )
            .expect("direct"),
        );
        assert_eq!(via_execute, direct);
        assert_eq!(via_execute, vec!["2|two", "3|three"]);
    }

    /// v1.58: result identity across parameter types (int, numeric,
    /// text, bool), including a NULL argument.
    #[test]
    fn v158_prepare_execute_param_types() {
        let (engine, wal, mut session) = v158_setup("ptypes");
        // int + numeric + text + bool in one statement.
        v158_run(
            &engine,
            &wal,
            &mut session,
            "PREPARE q4 (int, numeric, text, bool) AS SELECT a FROM t WHERE a = $1 AND b = $2 AND c = $3 AND d = $4",
        )
        .expect("prepare");
        let via_execute = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "EXECUTE q4(2, 2.5, 'two', false)",
            )
            .expect("execute"),
        );
        let direct = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT a FROM t WHERE a = 2 AND b = 2.5 AND c = 'two' AND d = false",
            )
            .expect("direct"),
        );
        assert_eq!(via_execute, direct);
        assert_eq!(via_execute, vec!["2"]);
        // NULL argument: `a = NULL` is never true, like the direct query.
        v158_run(
            &engine,
            &wal,
            &mut session,
            "PREPARE qn (int) AS SELECT a FROM t WHERE a = $1",
        )
        .expect("prepare");
        let via_execute =
            v158_rows(v158_run(&engine, &wal, &mut session, "EXECUTE qn(NULL)").expect("execute"));
        let direct = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT a FROM t WHERE a = NULL",
            )
            .expect("direct"),
        );
        assert_eq!(via_execute, direct);
        assert!(via_execute.is_empty());
    }

    /// v1.58: EXPLAIN EXECUTE plans the prepared statement with the
    /// arguments bound (PG19 custom-plan semantics) — the plan is
    /// identical to EXPLAIN of the substituted direct query.
    #[test]
    fn v158_explain_execute_matches_direct() {
        let (engine, wal, mut session) = v158_setup("explain");
        v158_run(
            &engine,
            &wal,
            &mut session,
            "PREPARE q (int) AS SELECT a FROM t WHERE a > $1",
        )
        .expect("prepare");
        let via_execute = v158_plan(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "EXPLAIN (COSTS OFF) EXECUTE q(1)",
            )
            .expect("explain execute"),
        );
        let direct = v158_plan(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE a > 1",
            )
            .expect("direct"),
        );
        assert_eq!(via_execute, direct);
        assert!(via_execute.iter().any(|l| l.contains("Seq Scan on t")));
    }

    /// v1.58: EXECUTE of an unknown name is 26000 (PG19
    /// ERRCODE_UNDEFINED_PSTATEMENT).
    #[test]
    fn v158_execute_unknown_name() {
        let (engine, wal, mut session) = v158_setup("unknown");
        let e = v158_run(&engine, &wal, &mut session, "EXECUTE nope").unwrap_err();
        assert_eq!(e.code, "26000");
        assert_eq!(e.message, "prepared statement \"nope\" does not exist");
        // Same for EXPLAIN EXECUTE.
        let e = v158_run(&engine, &wal, &mut session, "EXPLAIN EXECUTE nope").unwrap_err();
        assert_eq!(e.code, "26000");
    }

    /// v1.58: duplicate PREPARE is 42P05 (PG19
    /// ERRCODE_DUPLICATE_PSTATEMENT).
    #[test]
    fn v158_prepare_duplicate() {
        let (engine, wal, mut session) = v158_setup("dup");
        v158_run(&engine, &wal, &mut session, "PREPARE q AS SELECT 1").expect("prepare");
        let e = v158_run(&engine, &wal, &mut session, "PREPARE q AS SELECT 2").unwrap_err();
        assert_eq!(e.code, "42P05");
        assert_eq!(e.message, "prepared statement \"q\" already exists");
    }

    /// v1.58: wrong argument count is 42601 with PG's detail line
    /// (PG19 prepare.c EvaluateParams).
    #[test]
    fn v158_execute_wrong_arity() {
        let (engine, wal, mut session) = v158_setup("arity");
        v158_run(
            &engine,
            &wal,
            &mut session,
            "PREPARE q (int, int) AS SELECT $1 + $2",
        )
        .expect("prepare");
        let e = v158_run(&engine, &wal, &mut session, "EXECUTE q(1)").unwrap_err();
        assert_eq!(e.code, "42601");
        assert_eq!(
            e.message,
            "wrong number of parameters for prepared statement \"q\""
        );
        assert_eq!(
            e.detail.as_deref(),
            Some("Expected 2 parameters but got 1.")
        );
    }

    /// v1.58: DEALLOCATE of an unknown name is 26000 (PG19
    /// DropPreparedStatement); DEALLOCATE ALL clears everything and
    /// reports the PG tag.
    #[test]
    fn v158_deallocate_semantics() {
        let (engine, wal, mut session) = v158_setup("dealloc");
        let e = v158_run(&engine, &wal, &mut session, "DEALLOCATE nope").unwrap_err();
        assert_eq!(e.code, "26000");
        assert_eq!(e.message, "prepared statement \"nope\" does not exist");
        v158_run(&engine, &wal, &mut session, "PREPARE q AS SELECT 1").expect("prepare");
        // The optional PREPARE keyword parses (PG19 gram.y).
        match v158_run(&engine, &wal, &mut session, "DEALLOCATE PREPARE q").expect("deallocate") {
            ExecResult::Command { tag } => assert_eq!(tag, "DEALLOCATE"),
            other => panic!("expected Command, got {:?}", other),
        }
        // Gone now.
        let e = v158_run(&engine, &wal, &mut session, "EXECUTE q").unwrap_err();
        assert_eq!(e.code, "26000");
        // DEALLOCATE ALL clears the rest with PG's tag.
        v158_run(&engine, &wal, &mut session, "PREPARE q1 AS SELECT 1").expect("prepare");
        v158_run(&engine, &wal, &mut session, "PREPARE q2 AS SELECT 2").expect("prepare");
        match v158_run(&engine, &wal, &mut session, "DEALLOCATE ALL").expect("deallocate all") {
            ExecResult::Command { tag } => assert_eq!(tag, "DEALLOCATE ALL"),
            other => panic!("expected Command, got {:?}", other),
        }
        assert!(session.sql_prepared.is_empty());
    }

    /// v1.58: prepared statements are session-scoped — a second
    /// session cannot see (or execute) the first session's statements.
    #[test]
    fn v158_prepared_statements_are_session_scoped() {
        let (engine, wal, mut session_a) = v158_setup("scoped");
        let mut session_b = session_no_txn();
        v158_run(&engine, &wal, &mut session_a, "PREPARE q AS SELECT 1").expect("prepare");
        let e = v158_run(&engine, &wal, &mut session_b, "EXECUTE q").unwrap_err();
        assert_eq!(e.code, "26000");
        // And deallocating in B does not touch A's statement.
        v158_run(&engine, &wal, &mut session_b, "DEALLOCATE ALL").expect("deallocate all");
        v158_rows(v158_run(&engine, &wal, &mut session_a, "EXECUTE q").expect("execute"));
    }

    // --- v1.80: DROP COLUMN must survive a restart ---------------------

    /// Run each statement in autocommit against a fresh data dir, drop
    /// the server state, then reopen the directory (crash recovery) and
    /// return a live engine + WAL over the recovered state.
    fn v180_run_then_reopen(
        tag: &str,
        stmts: &[&str],
    ) -> (Arc<Mutex<Engine>>, Arc<Mutex<Wal>>, Session) {
        let dir = std::env::temp_dir().join(format!("rg180-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let (eng, wal) = crate::wal::Wal::open(&dir).expect("fresh open");
            let engine = Arc::new(Mutex::new(eng));
            let wal = Arc::new(Mutex::new(wal));
            let mut session = session_no_txn();
            for sql in stmts {
                v158_run(&engine, &wal, &mut session, sql)
                    .unwrap_or_else(|e| panic!("{sql}: {} {}", e.code, e.message));
            }
        }
        let (eng, wal) = crate::wal::Wal::open(&dir).expect("data dir must reopen after a restart");
        (
            Arc::new(Mutex::new(eng)),
            Arc::new(Mutex::new(wal)),
            session_no_txn(),
        )
    }

    #[test]
    fn v180_drop_column_before_indexed_column_survives_restart() {
        let (engine, wal, mut session) = v180_run_then_reopen(
            "plain",
            &[
                "CREATE TABLE t (b char, a int UNIQUE)",
                "INSERT INTO t VALUES ('x', 3)",
                "ALTER TABLE t DROP b",
                "INSERT INTO t VALUES (4)",
            ],
        );
        let rows = v158_rows(
            v158_run(&engine, &wal, &mut session, "SELECT * FROM t ORDER BY a").expect("select"),
        );
        assert_eq!(rows, vec!["3", "4"]);
        // The unique index still enforces on the shifted position.
        let err = v158_run(&engine, &wal, &mut session, "INSERT INTO t VALUES (3)")
            .expect_err("duplicate must be rejected after recovery");
        assert_eq!(err.code, "23505");
        // And the recovered state keeps accepting writes and restarts.
        v158_run(&engine, &wal, &mut session, "INSERT INTO t VALUES (5)").expect("insert");
    }

    #[test]
    fn v180_drop_column_without_later_writes_survives_restart() {
        // The rewrite alone (no later INSERT) was enough to brick v1.79.
        let (engine, wal, mut session) = v180_run_then_reopen(
            "norewrite",
            &[
                "CREATE TABLE t (b char, c text, a int UNIQUE)",
                "INSERT INTO t VALUES ('x', 'y', 3), ('z', 'w', 7)",
                "ALTER TABLE t DROP b",
            ],
        );
        let rows = v158_rows(
            v158_run(&engine, &wal, &mut session, "SELECT c, a FROM t ORDER BY a").expect("select"),
        );
        assert_eq!(rows, vec!["y|3", "w|7"]);
    }

    #[test]
    fn v180_drop_column_propagated_to_partition_survives_restart() {
        // The shape the PG19 insert_conflict suite hit: the partition's
        // own column order differs from the parent's, so the parent's
        // DROP COLUMN shifts the partition's unique index.
        let (engine, wal, mut session) = v180_run_then_reopen(
            "partition",
            &[
                "CREATE TABLE p (a int UNIQUE, b char) PARTITION BY LIST (a)",
                "CREATE TABLE p3 (b char, a int UNIQUE)",
                "ALTER TABLE p ATTACH PARTITION p3 FOR VALUES IN (3)",
                "INSERT INTO p VALUES (3, 'x')",
                "ALTER TABLE p DROP b",
                "INSERT INTO p VALUES (3) ON CONFLICT DO NOTHING",
            ],
        );
        let rows =
            v158_rows(v158_run(&engine, &wal, &mut session, "SELECT a FROM p3").expect("select"));
        assert_eq!(rows, vec!["3"]);
    }

    #[test]
    fn v180_recreate_table_with_same_index_name_in_one_txn_survives_restart() {
        // DROP TABLE + CREATE TABLE under the same name in one transaction
        // (PG allows it). v1.79 rejected the COMMIT with 40001 "relation
        // already exists": the commit-time rival check counted the version
        // this very transaction had dropped. The re-created same-named
        // unique index (shorter rows) must also survive recovery.
        let (engine, wal, mut session) = v180_run_then_reopen(
            "recreate",
            &[
                "CREATE TABLE t (b char, a int UNIQUE)",
                "INSERT INTO t VALUES ('x', 3)",
                "BEGIN",
                "DROP TABLE t",
                "CREATE TABLE t (a int UNIQUE)",
                "INSERT INTO t VALUES (9)",
                "COMMIT",
            ],
        );
        let rows =
            v158_rows(v158_run(&engine, &wal, &mut session, "SELECT a FROM t").expect("select"));
        assert_eq!(rows, vec!["9"]);
        let err = v158_run(&engine, &wal, &mut session, "INSERT INTO t VALUES (9)")
            .expect_err("unique index must survive recovery");
        assert_eq!(err.code, "23505");
    }

    // --- v1.80: DROP COLUMN on partitioned tables -------------------------

    fn v180_session(tag: &str) -> (Arc<Mutex<Engine>>, Arc<Mutex<Wal>>, Session) {
        (
            Arc::new(Mutex::new(Engine::new())),
            scratch_wal(&format!("rg180-{tag}")),
            session_no_txn(),
        )
    }

    fn v180_exec(
        engine: &Arc<Mutex<Engine>>,
        wal: &Arc<Mutex<Wal>>,
        session: &mut Session,
        stmts: &[&str],
    ) {
        for sql in stmts {
            v158_run(engine, wal, session, sql)
                .unwrap_or_else(|e| panic!("{sql}: {} {}", e.code, e.message));
        }
    }

    #[test]
    fn v180_drop_partition_key_column_is_rejected() {
        // PG19 ATExecDropColumn: 42P16 "cannot drop column ... because it
        // is part of the partition key of relation ...". v1.79 accepted it.
        let (engine, wal, mut session) = v180_session("pkey-reject");
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &[
                "CREATE TABLE p (x int, a int) PARTITION BY LIST (a)",
                "CREATE TABLE q (a int, b int) PARTITION BY RANGE ((a + 1))",
            ],
        );
        let err = v158_run(&engine, &wal, &mut session, "ALTER TABLE p DROP a")
            .expect_err("dropping a key column must fail");
        assert_eq!(err.code, "42P16");
        assert!(err.message.contains("partition key"), "{}", err.message);
        let err = v158_run(&engine, &wal, &mut session, "ALTER TABLE q DROP a")
            .expect_err("dropping a column used by a key expression must fail");
        assert_eq!(err.code, "42P16");
        // Non-key columns still drop.
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &["ALTER TABLE p DROP x", "ALTER TABLE q DROP b"],
        );
    }

    #[test]
    fn v180_drop_column_before_list_key_keeps_routing() {
        // v1.79: the key position went stale, and the next CREATE TABLE
        // ... PARTITION OF panicked (partition.rs, index out of bounds).
        let (engine, wal, mut session) = v180_session("pkey-list");
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &[
                "CREATE TABLE p (x int, a int) PARTITION BY LIST (a)",
                "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
                "ALTER TABLE p DROP x",
                "CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)",
                "INSERT INTO p VALUES (1), (2)",
            ],
        );
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT tableoid::regclass, a FROM p ORDER BY a",
            )
            .expect("select"),
        );
        assert_eq!(rows, vec!["p1|1", "p2|2"]);
        let err = v158_run(&engine, &wal, &mut session, "INSERT INTO p VALUES (3)")
            .expect_err("no partition for 3");
        assert_eq!(err.code, "23514");
    }

    #[test]
    fn v180_drop_column_before_range_key_keeps_routing() {
        // v1.79: routing read the stale key position and panicked
        // (partition.rs eval_table_part_key, index out of bounds).
        let (engine, wal, mut session) = v180_session("pkey-range");
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &[
                "CREATE TABLE p (a int, b int, c int) PARTITION BY RANGE (c)",
                "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
                "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20)",
                "ALTER TABLE p DROP a",
                "INSERT INTO p VALUES (1, 5), (2, 15)",
            ],
        );
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT tableoid::regclass, b, c FROM p ORDER BY c",
            )
            .expect("select"),
        );
        assert_eq!(rows, vec!["p1|1|5", "p2|2|15"]);
    }

    // --- v1.80: partitioning must survive a restart -------------------------

    #[test]
    fn v180_partitioning_survives_restart() {
        // v1.79 never WAL-logged partition metadata (only checkpoints held
        // it). After a crash, the parent was a plain table: its existing
        // rows vanished from `SELECT ... FROM p`, new rows landed in the
        // parent itself, and unroutable rows were accepted.
        let (engine, wal, mut session) = v180_run_then_reopen(
            "partitions",
            &[
                "CREATE TABLE p (a int, b text) PARTITION BY LIST (a)",
                "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
                "CREATE TABLE c3 (b text, a int)",
                "ALTER TABLE p ATTACH PARTITION c3 FOR VALUES IN (3)",
                "CREATE TABLE r (a int, k int) PARTITION BY RANGE (k)",
                "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10) PARTITION BY LIST (a)",
                "CREATE TABLE r1a PARTITION OF r1 FOR VALUES IN (7)",
                "INSERT INTO p VALUES (1, 'one'), (3, 'three')",
                "INSERT INTO r VALUES (7, 5)",
            ],
        );
        // Rows written before the crash are still reachable via the parent.
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT tableoid::regclass, a, b FROM p ORDER BY a",
            )
            .expect("select"),
        );
        assert_eq!(rows, vec!["p1|1|one", "c3|3|three"]);
        // New rows still route, including into the attached partition.
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &[
                "INSERT INTO p VALUES (1, 'uno'), (3, 'tres')",
                "INSERT INTO r VALUES (7, 6)",
            ],
        );
        let rows = v158_rows(
            v158_run(&engine, &wal, &mut session, "SELECT count(*) FROM c3").expect("count"),
        );
        assert_eq!(rows, vec!["2"]);
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT tableoid::regclass, k FROM r ORDER BY k",
            )
            .expect("sub-partitioned select"),
        );
        assert_eq!(rows, vec!["r1a|5", "r1a|6"]);
        // Unroutable rows are still rejected.
        let err = v158_run(
            &engine,
            &wal,
            &mut session,
            "INSERT INTO p VALUES (5, 'five')",
        )
        .expect_err("no partition for 5");
        assert_eq!(err.code, "23514");
    }

    #[test]
    fn v180_partition_key_shift_survives_restart() {
        // The DROP COLUMN key shift (v1.80) must be durable too.
        let (engine, wal, mut session) = v180_run_then_reopen(
            "pkey-shift",
            &[
                "CREATE TABLE p (x int, a int) PARTITION BY LIST (a)",
                "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
                "ALTER TABLE p DROP x",
            ],
        );
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &[
                "CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)",
                "INSERT INTO p VALUES (1), (2)",
            ],
        );
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT tableoid::regclass, a FROM p ORDER BY a",
            )
            .expect("select"),
        );
        assert_eq!(rows, vec!["p1|1", "p2|2"]);
    }

    // --- v1.80: triggers on temp tables ----------------------------------

    #[test]
    fn v180_trigger_on_temp_table() {
        // v1.79: CREATE TRIGGER / DROP TRIGGER versioned the table through
        // the permanent-table catalog, which never holds temp tables, and
        // panicked ("table still visible"), killing the connection. Hit by
        // PG19 copy2, rangefuncs and with.
        let (engine, wal, mut session) = v180_session("temp-trigger");
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &[
                "CREATE TEMP TABLE x (a int, b text)",
                "CREATE FUNCTION fill_b() RETURNS trigger AS $$ BEGIN NEW.b := 'set'; RETURN NEW; END $$ LANGUAGE plpgsql",
                "CREATE TRIGGER trg BEFORE INSERT ON x FOR EACH ROW EXECUTE PROCEDURE fill_b()",
                "INSERT INTO x (a) VALUES (1)",
            ],
        );
        let rows =
            v158_rows(v158_run(&engine, &wal, &mut session, "SELECT a, b FROM x").expect("select"));
        assert_eq!(rows, vec!["1|set"], "the trigger fired");
        // DROP TRIGGER is transactional on temp tables too.
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &[
                "BEGIN",
                "DROP TRIGGER trg ON x",
                "ROLLBACK",
                "INSERT INTO x (a) VALUES (2)",
            ],
        );
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &["DROP TRIGGER trg ON x", "INSERT INTO x (a) VALUES (3)"],
        );
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT a, coalesce(b, '-') FROM x ORDER BY a",
            )
            .expect("select"),
        );
        assert_eq!(rows, vec!["1|set", "2|set", "3|-"]);
    }

    #[test]
    fn v180_attach_partition_after_dropped_columns() {
        // PG19 foreign_key's "irregular definitions" hierarchy: a two-column
        // range key on a parent with a dropped column, and a child with
        // three dropped columns. v1.79 crashed on the ATTACH (stale key
        // position) and corrupted the cluster on restart.
        let (engine, wal, mut session) = v180_run_then_reopen(
            "fk-irregular",
            &[
                "CREATE TABLE fk_partitioned_fk (b int, fdrop1 int, a int) PARTITION BY RANGE (a, b)",
                "ALTER TABLE fk_partitioned_fk DROP COLUMN fdrop1",
                "CREATE TABLE fk_partitioned_fk_1 (fdrop1 int, fdrop2 int, a int, fdrop3 int, b int)",
                "ALTER TABLE fk_partitioned_fk_1 DROP COLUMN fdrop1, DROP COLUMN fdrop2, DROP COLUMN fdrop3",
                "ALTER TABLE fk_partitioned_fk ATTACH PARTITION fk_partitioned_fk_1 FOR VALUES FROM (0,0) TO (1000,1000)",
                "CREATE TABLE fk_partitioned_fk_2 PARTITION OF fk_partitioned_fk FOR VALUES FROM (1000,1000) TO (2000,2000)",
            ],
        );
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &["INSERT INTO fk_partitioned_fk (a, b) VALUES (500, 501), (1500, 1501)"],
        );
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT tableoid::regclass, a, b FROM fk_partitioned_fk ORDER BY a",
            )
            .expect("select"),
        );
        assert_eq!(
            rows,
            vec![
                "fk_partitioned_fk_1|500|501",
                "fk_partitioned_fk_2|1500|1501"
            ]
        );
        // Overlap is still detected against the reattached children.
        let err = v158_run(
            &engine,
            &wal,
            &mut session,
            "CREATE TABLE fk_partitioned_fk_x PARTITION OF fk_partitioned_fk FOR VALUES FROM (10,10) TO (20,20)",
        )
        .expect_err("overlaps fk_partitioned_fk_1");
        assert!(err.message.contains("would overlap"), "{}", err.message);
    }

    #[test]
    fn v180_casts_in_defaults_and_checks_survive_restart() {
        // v1.79 wrote cast types into the WAL's constraint encoding as bare
        // multi-word names, and recovery refused the data directory ("bad
        // constraints for table ..."). Hit by PG19 triggers' log_table.
        let (engine, wal, mut session) = v180_run_then_reopen(
            "cast-defaults",
            &[
                "CREATE TABLE log_table (tstamp timestamp DEFAULT timeofday()::timestamp)",
                "CREATE TABLE d (
                    a timestamptz DEFAULT '2020-01-02 03:04:05+00'::timestamptz,
                    b float8 DEFAULT '1.5'::double precision,
                    c text DEFAULT 'abcdefgh'::varchar(5),
                    e text DEFAULT 'x'::char(3),
                    f numeric DEFAULT 1.005::numeric(10,2),
                    g int DEFAULT ('{7,8}'::int[])[2],
                    h text CHECK (h::\"char\"::text <> 'z')
                )",
            ],
        );
        // (timeofday() itself is not implemented yet; the table surviving
        // recovery is what v1.79 broke.)
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT count(*) FROM log_table",
            )
            .expect("select"),
        );
        assert_eq!(rows, vec!["0"]);
        v180_exec(
            &engine,
            &wal,
            &mut session,
            &["INSERT INTO d DEFAULT VALUES"],
        );
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT b, c, length(e), f, g FROM d",
            )
            .expect("select"),
        );
        // char(3) -> text drops the blank padding (PG bpchar-to-text), so length 1.
        assert_eq!(rows, vec!["1.5|abcde|1|1.01|8"]);
        let err = v158_run(
            &engine,
            &wal,
            &mut session,
            "INSERT INTO d (h) VALUES ('zz')",
        )
        .expect_err("CHECK still enforced after recovery");
        assert_eq!(err.code, "23514");
    }

    #[test]
    fn v180_multi_action_alter_survives_checkpoint() {
        // Two DROP COLUMNs in one statement version the table twice in one
        // transaction. v1.79 logged BOTH AlterTable records with the final
        // (3-column) shape while the first rewrite's rows were 4 wide. Replay
        // built an inconsistent intermediate version, the next CHECKPOINT
        // wrote it, and the data directory refused to open ("checkpoint.dat
        // is corrupt (row/column count mismatch)"). Hit by PG19
        // insert_conflict (dropcol) once later suites checkpointed.
        let dir = std::env::temp_dir().join("rg180-multi-alter");
        let _ = std::fs::remove_dir_all(&dir);
        let open = || {
            let (eng, wal) = crate::wal::Wal::open(&dir).expect("data dir must open");
            (
                Arc::new(Mutex::new(eng)),
                Arc::new(Mutex::new(wal)),
                session_no_txn(),
            )
        };
        {
            let (engine, wal, mut session) = open();
            v180_exec(
                &engine,
                &wal,
                &mut session,
                &[
                    "CREATE TABLE t (k int PRIMARY KEY, d1 int, keep1 text, d2 numeric, keep2 float)",
                    "INSERT INTO t VALUES (1, 1, 'one', 1, 1.5)",
                    "ALTER TABLE t DROP COLUMN d1, DROP COLUMN d2",
                    "INSERT INTO t VALUES (2, 'two', 2.5)",
                ],
            );
        }
        {
            // Replay the WAL, then checkpoint the replayed state.
            let (engine, wal, mut session) = open();
            v180_exec(&engine, &wal, &mut session, &["CHECKPOINT"]);
        }
        let (engine, wal, mut session) = open();
        let rows = v158_rows(
            v158_run(&engine, &wal, &mut session, "SELECT * FROM t ORDER BY k").expect("select"),
        );
        assert_eq!(rows, vec!["1|one|1.5", "2|two|2.5"]);
        let err = v158_run(
            &engine,
            &wal,
            &mut session,
            "INSERT INTO t VALUES (1, 'dup', 0)",
        )
        .expect_err("primary key survives");
        assert_eq!(err.code, "23505");
    }

    #[test]
    fn v235_multi_action_alter_rewrite_then_metadata_survives_replay_checkpoint() {
        // A multi-action ALTER whose FIRST action rewrites rows (ADD
        // COLUMN ... AS IDENTITY) and whose LAST action is metadata-only
        // (ALTER COLUMN ... SET GENERATED ALWAYS), in one statement.
        // Replay copied the rows for the metadata action from the
        // ORIGINAL version — its by-xmin search matched every version
        // the transaction superseded and returned the oldest — leaving
        // 2-wide rows in the live 3-column version. The next CHECKPOINT
        // wrote them verbatim and the data directory refused to open
        // ("checkpoint.dat is corrupt (row/column count mismatch)").
        // Reproduced on the v2.34 base from identity.sql's itest3
        // sequence; hit in the v2.35 ship schedule as "server
        // unrecoverable during eager_aggregate".
        let dir = std::env::temp_dir().join("rg235-multi-alter-replay");
        let _ = std::fs::remove_dir_all(&dir);
        let open = || {
            let (eng, wal) = crate::wal::Wal::open(&dir).expect("data dir must open");
            (
                Arc::new(Mutex::new(eng)),
                Arc::new(Mutex::new(wal)),
                session_no_txn(),
            )
        };
        {
            let (engine, wal, mut session) = open();
            v180_exec(
                &engine,
                &wal,
                &mut session,
                &[
                    "CREATE TABLE itest3 (a smallint generated by default as identity (start with 7 increment by 5), b text)",
                    "INSERT INTO itest3 DEFAULT VALUES",
                    "INSERT INTO itest3 DEFAULT VALUES",
                    "INSERT INTO itest3 VALUES (DEFAULT, 'a')",
                    "ALTER TABLE itest3 ADD COLUMN c int GENERATED BY DEFAULT AS IDENTITY, ALTER COLUMN c SET GENERATED ALWAYS",
                    "INSERT INTO itest3 DEFAULT VALUES",
                ],
            );
        }
        {
            // Replay the WAL, then checkpoint the replayed state — the
            // exact sequence that bricked the schedule data directory.
            let (engine, wal, mut session) = open();
            let rows = v158_rows(
                v158_run(
                    &engine,
                    &wal,
                    &mut session,
                    "SELECT * FROM itest3 ORDER BY a",
                )
                .expect("select after replay"),
            );
            assert_eq!(
                rows,
                vec!["7|NULL|1", "12|NULL|2", "17|a|3", "22|NULL|4"],
                "replayed rows must carry the rewritten third column"
            );
            v180_exec(&engine, &wal, &mut session, &["CHECKPOINT"]);
        }
        let (engine, wal, mut session) = open();
        let rows = v158_rows(
            v158_run(
                &engine,
                &wal,
                &mut session,
                "SELECT * FROM itest3 ORDER BY a",
            )
            .expect("select after checkpoint load"),
        );
        assert_eq!(rows, vec!["7|NULL|1", "12|NULL|2", "17|a|3", "22|NULL|4"]);
    }
}
