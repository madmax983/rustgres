/// v2.67: ALTER_TABLE RESIDUE cluster A — pg_locks virtual relation,
/// the per-session relation-lock registry with PG19 lock levels,
/// pg_current_xact_id(), and max() over a user enum in declaration
/// order (covered indirectly through the my_locks view shape).
/// Ground truth: PG19 src/test/regress/sql/alter_table.sql
/// (lock-levels section) + expected/alter_table.out.
use super::*;
use crate::sql::parse_statement;

fn engine() -> Engine {
    Engine::new()
}

fn run_xid(eng: &mut Engine, sql: &str, session: u64, xid: u64) -> Result<ExecResult, ExecError> {
    let stmt = parse_statement(sql).map_err(|e| exec_err(e.code, e.message))?;
    let snap = eng.take_snapshot();
    let mut writes = Vec::new();
    let mut ctx = StmtCtx {
        privs_suppressed: false,
        snap: &snap,
        own: xid,
        write_xid: xid,
        all_xids: vec![xid],
        level: IsolationLevel::ReadCommitted,
        writes: &mut writes,
        session,
        role: "postgres",
        read_only: false,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    execute(eng, &mut ctx, &stmt)
}

fn rows_xid(eng: &mut Engine, sql: &str, session: u64, xid: u64) -> Vec<Vec<String>> {
    match run_xid(eng, sql, session, xid)
        .unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message))
    {
        ExecResult::Select { rows, .. } => rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.to_text().unwrap_or_else(|| "NULL".to_string()))
                    .collect()
            })
            .collect(),
        other => panic!("expected Select for {sql}, got {other:?}"),
    }
}

const MY_LOCKS: &str = "create or replace view my_locks as
    select case when c.relname like 'pg_toast%' then 'pg_toast' else c.relname end,
           max(mode::lockmodes) as max_lockmode
    from pg_locks l join pg_class c on l.relation = c.oid
    where virtualtransaction = (
        select virtualtransaction from pg_locks
        where transactionid = pg_current_xact_id()::xid)
    and locktype = 'relation'
    and relnamespace != (select oid from pg_namespace where nspname = 'pg_catalog')
    and c.relname != 'my_locks'
    group by c.relname";

fn setup(eng: &mut Engine, session: u64) {
    run_xid(
        eng,
        "create type lockmodes as enum ('SIReadLock','AccessShareLock','RowShareLock',\
         'RowExclusiveLock','ShareUpdateExclusiveLock','ShareLock','ShareRowExclusiveLock',\
         'ExclusiveLock','AccessExclusiveLock')",
        session,
        9,
    )
    .unwrap();
    run_xid(eng, MY_LOCKS, session, 9).unwrap();
    run_xid(
        eng,
        "create table alterlock (f1 int primary key, f2 text)",
        session,
        9,
    )
    .unwrap();
    run_xid(eng, "insert into alterlock values (1, 'foo')", session, 9).unwrap();
    run_xid(
        eng,
        "create table alterlock2 (f3 int primary key, f1 int)",
        session,
        9,
    )
    .unwrap();
    run_xid(eng, "insert into alterlock2 values (1, 1)", session, 9).unwrap();
}

fn my_locks(eng: &mut Engine, session: u64, xid: u64) -> Vec<Vec<String>> {
    rows_xid(eng, "select * from my_locks order by 1", session, xid)
}

#[test]
fn pg_locks_base_rows_and_current_xact_id() {
    let mut eng = engine();
    let got = rows_xid(
        &mut eng,
        "select locktype, mode, granted from pg_locks order by 1",
        101,
        9,
    );
    assert_eq!(
        got,
        vec![
            vec!["transactionid", "ExclusiveLock", "t"],
            vec!["virtualxid", "ExclusiveLock", "t"],
        ]
    );
    let got = rows_xid(&mut eng, "select pg_current_xact_id()", 101, 9);
    assert_eq!(got, vec![vec!["9"]]);
    // The transactionid row matches pg_current_xact_id()::xid.
    let got = rows_xid(
        &mut eng,
        "select count(*) from pg_locks where transactionid = pg_current_xact_id()::xid",
        101,
        9,
    );
    assert_eq!(got, vec![vec!["1"]]);
}

#[test]
fn set_statistics_locks_share_update_exclusive_only() {
    let mut eng = engine();
    setup(&mut eng, 102);
    run_xid(
        &mut eng,
        "alter table alterlock alter column f2 set statistics 150",
        102,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 102, 9),
        vec![vec!["alterlock", "ShareUpdateExclusiveLock"]]
    );
    // A different session sees none of this session's locks.
    assert!(my_locks(&mut eng, 999, 9).is_empty());
}

#[test]
fn set_reloptions_locks_toast_too() {
    let mut eng = engine();
    setup(&mut eng, 103);
    run_xid(
        &mut eng,
        "alter table alterlock set (fillfactor = 100)",
        103,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 103, 9),
        vec![
            vec!["alterlock", "ShareUpdateExclusiveLock"],
            vec!["pg_toast", "ShareUpdateExclusiveLock"],
        ]
    );
}

#[test]
fn set_storage_and_set_default_are_access_exclusive() {
    let mut eng = engine();
    setup(&mut eng, 104);
    run_xid(
        &mut eng,
        "alter table alterlock alter column f2 set storage extended",
        104,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 104, 9),
        vec![vec!["alterlock", "AccessExclusiveLock"]]
    );
    run_xid(
        &mut eng,
        "alter table alterlock alter column f2 set default 'x'",
        114,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 114, 9),
        vec![vec!["alterlock", "AccessExclusiveLock"]]
    );
}

#[test]
fn cluster_on_locks_index() {
    let mut eng = engine();
    setup(&mut eng, 105);
    run_xid(
        &mut eng,
        "alter table alterlock cluster on alterlock_pkey",
        105,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 105, 9),
        vec![
            vec!["alterlock", "ShareUpdateExclusiveLock"],
            vec!["alterlock_pkey", "ShareUpdateExclusiveLock"],
        ]
    );
}

#[test]
fn fk_add_validate_and_trigger_lock_levels() {
    let mut eng = engine();
    setup(&mut eng, 106);
    // CREATE TRIGGER: ShareRowExclusiveLock on the table.
    run_xid(
        &mut eng,
        "create function ttdummy() returns trigger language plpgsql as \
         $$ begin return new; end $$",
        106,
        9,
    )
    .unwrap();
    run_xid(
        &mut eng,
        "create trigger ttdummy before delete or update on alterlock \
         for each row execute procedure ttdummy(1, 1)",
        106,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 106, 9),
        vec![vec!["alterlock", "ShareRowExclusiveLock"]]
    );
    // ADD FOREIGN KEY (validating): SRE on both tables, AccessShare
    // on both PK indexes.
    run_xid(
        &mut eng,
        "alter table alterlock2 add foreign key (f1) references alterlock (f1)",
        116,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 116, 9),
        vec![
            vec!["alterlock", "ShareRowExclusiveLock"],
            vec!["alterlock2", "ShareRowExclusiveLock"],
            vec!["alterlock2_pkey", "AccessShareLock"],
            vec!["alterlock_pkey", "AccessShareLock"],
        ]
    );
    // NOT VALID: no AccessShare on the referencing side's PK index.
    run_xid(
        &mut eng,
        "alter table alterlock2 add constraint nv2 foreign key (f1) \
         references alterlock (f1) not valid",
        117,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 117, 9),
        vec![
            vec!["alterlock", "ShareRowExclusiveLock"],
            vec!["alterlock2", "ShareRowExclusiveLock"],
            vec!["alterlock_pkey", "AccessShareLock"],
        ]
    );
    // VALIDATE: RowShare on referenced, SUE on owner, AccessShare on
    // both PK indexes.
    run_xid(
        &mut eng,
        "alter table alterlock2 validate constraint nv2",
        118,
        9,
    )
    .unwrap();
    assert_eq!(
        my_locks(&mut eng, 118, 9),
        vec![
            vec!["alterlock", "RowShareLock"],
            vec!["alterlock2", "ShareUpdateExclusiveLock"],
            vec!["alterlock2_pkey", "AccessShareLock"],
            vec!["alterlock_pkey", "AccessShareLock"],
        ]
    );
}

#[test]
fn rename_lock_levels_by_form() {
    let mut eng = engine();
    setup(&mut eng, 107);
    run_xid(&mut eng, "create table rit (a int)", 107, 9).unwrap();
    run_xid(&mut eng, "create index rit_idx on rit (a)", 107, 9).unwrap();
    let probe = "select relation::regclass, mode from pg_locks \
                 where pid = pg_backend_pid() and locktype = 'relation' \
                 order by relation::regclass::text";
    // ALTER INDEX on a table: RenameRelation, AccessExclusiveLock.
    run_xid(&mut eng, "alter index rit rename to rit2", 107, 9).unwrap();
    assert_eq!(
        rows_xid(&mut eng, probe, 107, 9),
        vec![vec!["rit2", "AccessExclusiveLock"]]
    );
    // ALTER INDEX on an index: ShareUpdateExclusiveLock.
    run_xid(&mut eng, "alter index rit_idx rename to rit_idx2", 127, 9).unwrap();
    assert_eq!(
        rows_xid(&mut eng, probe, 127, 9),
        vec![vec!["rit_idx2", "ShareUpdateExclusiveLock"]]
    );
    // ALTER TABLE on an index: AccessExclusiveLock.
    run_xid(&mut eng, "alter table rit_idx2 rename to rit_idx3", 137, 9).unwrap();
    assert_eq!(
        rows_xid(&mut eng, probe, 137, 9),
        vec![vec!["rit_idx3", "AccessExclusiveLock"]]
    );
}

#[test]
fn view_reloption_lock_and_reset_tolerance() {
    let mut eng = engine();
    setup(&mut eng, 108);
    // SET of an unknown view option errors 22023; RESET tolerates it.
    let e = run_xid(
        &mut eng,
        "alter view my_locks set (autovacuum_enabled = false)",
        108,
        9,
    )
    .unwrap_err();
    assert_eq!(e.code, "22023");
    run_xid(
        &mut eng,
        "alter view my_locks reset (autovacuum_enabled)",
        108,
        9,
    )
    .unwrap();
    // ALTER VIEW SET (security_barrier): AccessExclusiveLock on the
    // view (observed through a pg_locks probe filtered to it).
    run_xid(
        &mut eng,
        "alter view my_locks set (security_barrier = off)",
        128,
        9,
    )
    .unwrap();
    let got = rows_xid(
        &mut eng,
        "select mode from pg_locks where locktype = 'relation' \
         and relation = (select oid from pg_class where relname = 'my_locks')",
        128,
        9,
    );
    assert_eq!(got, vec![vec!["AccessExclusiveLock"]]);
}
