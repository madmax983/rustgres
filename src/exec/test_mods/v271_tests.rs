/// v2.71: ALTER_TABLE RESIDUE cluster C — reloptions forms.
/// Ground truth: PG19 reloptions.c parseRelOptionsInternal /
/// transformRelOptions and the vendored reloptions.sql / vacuum.sql
/// expected outputs. (The brief's OVERRIDING + partitioned-table
/// 0A000 half was probed already-present at the v2.70 base; the
/// stored-pg_class.reloptions half is what lands here.)
use super::*;
use crate::sql::parse_statement;

fn engine() -> Engine {
    Engine::new()
}

fn run(eng: &mut Engine, sql: &str) -> Result<ExecResult, ExecError> {
    let stmt = parse_statement(sql).map_err(|e| exec_err(e.code, e.message))?;
    let snap = eng.take_snapshot();
    let mut writes = Vec::new();
    let mut ctx = StmtCtx {
        privs_suppressed: false,
        snap: &snap,
        own: 9,
        write_xid: 9,
        all_xids: vec![9],
        level: IsolationLevel::ReadCommitted,
        writes: &mut writes,
        session: 0,
        role: "postgres",
        read_only: false,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    execute(eng, &mut ctx, &stmt)
}

fn text_rows(rs: &[Row]) -> Vec<Vec<String>> {
    rs.iter()
        .map(|r| {
            r.iter()
                .map(|v| v.to_text().unwrap_or_else(|| "NULL".to_string()))
                .collect()
        })
        .collect()
}

fn rows(eng: &mut Engine, sql: &str) -> Vec<Vec<String>> {
    match run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message)) {
        ExecResult::Select { rows, .. } => text_rows(&rows),
        other => panic!("expected Select for {sql}, got {other:?}"),
    }
}

fn ok(eng: &mut Engine, sql: &str) {
    run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message));
}

fn err(eng: &mut Engine, sql: &str) -> ExecError {
    match run(eng, sql) {
        Ok(_) => panic!("{sql} unexpectedly succeeded"),
        Err(e) => e,
    }
}

fn reloptions(eng: &mut Engine, rel: &str) -> String {
    let r = rows(
        eng,
        &format!("select reloptions from pg_class where oid = '{rel}'::regclass"),
    );
    assert_eq!(r.len(), 1, "pg_class row for {rel}");
    r[0][0].clone()
}

#[test]
fn v271_create_with_stores_reloptions_in_written_order() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table rt (i int) with (FiLLFaCToR=30, autovacuum_enabled=false, autovacuum_analyze_scale_factor=0.2)",
    );
    assert_eq!(
        reloptions(&mut eng, "rt"),
        "{fillfactor=30,autovacuum_enabled=false,autovacuum_analyze_scale_factor=0.2}"
    );
}

#[test]
fn v271_create_with_validation_errors() {
    let mut eng = engine();
    assert_eq!(
        err(&mut eng, "create table e1 (i int) with (fillfactor=110)").code,
        "22023"
    );
    assert_eq!(
        err(
            &mut eng,
            "create table e1 (i int) with (autovacuum_analyze_scale_factor=110.0)"
        )
        .code,
        "22023"
    );
    assert_eq!(
        err(
            &mut eng,
            "create table e1 (i int) with (not_existing_option=2)"
        )
        .code,
        "22023"
    );
    assert_eq!(
        err(
            &mut eng,
            "create table e1 (i int) with (not_existing_namespace.fillfactor=2)"
        )
        .code,
        "22023"
    );
    assert_eq!(
        err(
            &mut eng,
            "create table e1 (i int) with (fillfactor=30, fillfactor=40)"
        )
        .code,
        "22023"
    );
    // Bare name on a non-boolean option validates as value "true".
    assert_eq!(
        err(&mut eng, "create table e1 (i int) with (fillfactor)").code,
        "22023"
    );
    assert_eq!(
        err(
            &mut eng,
            "create table e1 (i int) with (autovacuum_enabled=12)"
        )
        .code,
        "22023"
    );
}

#[test]
fn v271_bare_ternary_and_bool_forms() {
    let mut eng = engine();
    ok(&mut eng, "create table rt (i int) with (vacuum_truncate)");
    assert_eq!(reloptions(&mut eng, "rt"), "{vacuum_truncate=true}");
    ok(
        &mut eng,
        "create table rt2 (i int) with (vacuum_truncate=FaLS)",
    );
    assert_eq!(reloptions(&mut eng, "rt2"), "{vacuum_truncate=fals}");
}

#[test]
fn v271_alter_set_transform_order_and_reset() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table rt (i int) with (fillfactor=30, autovacuum_enabled=false, autovacuum_analyze_scale_factor=0.2)",
    );
    // PG transformRelOptions: unmentioned old options first (old
    // order), then the new list in written order.
    ok(
        &mut eng,
        "alter table rt set (fillfactor=31, autovacuum_analyze_scale_factor=0.3)",
    );
    assert_eq!(
        reloptions(&mut eng, "rt"),
        "{autovacuum_enabled=false,fillfactor=31,autovacuum_analyze_scale_factor=0.3}"
    );
    // Bare boolean in SET means true.
    ok(
        &mut eng,
        "alter table rt set (autovacuum_enabled, fillfactor=32)",
    );
    assert_eq!(
        reloptions(&mut eng, "rt"),
        "{autovacuum_analyze_scale_factor=0.3,autovacuum_enabled=true,fillfactor=32}"
    );
    ok(&mut eng, "alter table rt reset (fillfactor)");
    assert_eq!(
        reloptions(&mut eng, "rt"),
        "{autovacuum_analyze_scale_factor=0.3,autovacuum_enabled=true}"
    );
    ok(
        &mut eng,
        "alter table rt reset (autovacuum_enabled, autovacuum_analyze_scale_factor)",
    );
    assert_eq!(reloptions(&mut eng, "rt"), "NULL");
    // RESET of an unknown option errors; of a known unset one is fine.
    assert_eq!(
        err(&mut eng, "alter table rt reset (illegal_option)").code,
        "22023"
    );
    ok(&mut eng, "alter table rt reset (fillfactor)");
}

#[test]
fn v271_toast_namespace_rides_to_toast_row() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table rt (s varchar) with (toast.autovacuum_vacuum_cost_delay=23, fillfactor=40)",
    );
    // Heap row carries only the heap options.
    assert_eq!(reloptions(&mut eng, "rt"), "{fillfactor=40}");
    let toast = rows(
        &mut eng,
        "select reloptions from pg_class where oid = (select reltoastrelid from pg_class where oid = 'rt'::regclass)",
    );
    assert_eq!(toast[0][0], "{autovacuum_vacuum_cost_delay=23}");
    ok(
        &mut eng,
        "alter table rt set (toast.autovacuum_vacuum_cost_delay=24)",
    );
    let toast = rows(
        &mut eng,
        "select reloptions from pg_class where oid = (select reltoastrelid from pg_class where oid = 'rt'::regclass)",
    );
    assert_eq!(toast[0][0], "{autovacuum_vacuum_cost_delay=24}");
    ok(
        &mut eng,
        "alter table rt reset (toast.autovacuum_vacuum_cost_delay)",
    );
    let toast = rows(
        &mut eng,
        "select reloptions from pg_class where oid = (select reltoastrelid from pg_class where oid = 'rt'::regclass)",
    );
    assert_eq!(toast[0][0], "NULL");
}

#[test]
fn v271_vacuum_index_cleanup_enum() {
    let mut eng = engine();
    ok(&mut eng, "create table vic (a int)");
    ok(&mut eng, "alter table vic set (vacuum_index_cleanup=false)");
    ok(&mut eng, "alter table vic set (vacuum_index_cleanup=auto)");
    assert_eq!(reloptions(&mut eng, "vic"), "{vacuum_index_cleanup=auto}");
    ok(
        &mut eng,
        "alter table vic set (vacuum_index_cleanup=true, toast.vacuum_index_cleanup=yes)",
    );
    assert_eq!(reloptions(&mut eng, "vic"), "{vacuum_index_cleanup=true}");
    assert_eq!(
        err(
            &mut eng,
            "alter table vic set (vacuum_index_cleanup=banana)"
        )
        .code,
        "22023"
    );
}

#[test]
fn v271_index_reloptions_create_and_alter() {
    let mut eng = engine();
    ok(&mut eng, "create table rt (s varchar)");
    ok(
        &mut eng,
        "create index rt_idx on rt (s) with (fillfactor=30)",
    );
    assert_eq!(reloptions(&mut eng, "rt_idx"), "{fillfactor=30}");
    ok(&mut eng, "alter index rt_idx set (fillfactor=40)");
    assert_eq!(reloptions(&mut eng, "rt_idx"), "{fillfactor=40}");
    ok(&mut eng, "alter index rt_idx reset (fillfactor)");
    assert_eq!(reloptions(&mut eng, "rt_idx"), "NULL");
    assert_eq!(
        err(
            &mut eng,
            "create index bad_idx on rt (s) with (fillfactor=9)"
        )
        .code,
        "22023"
    );
}

#[test]
fn v271_partitioned_set_still_0a000_and_leaf_stores() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table parted (a int, b int) partition by range (a)",
    );
    assert_eq!(
        err(&mut eng, "alter table parted set (fillfactor=100)").code,
        "0A000"
    );
    ok(
        &mut eng,
        "create table parted_p1 partition of parted for values from (0) to (10)",
    );
    ok(&mut eng, "alter table parted_p1 set (fillfactor=90)");
    assert_eq!(reloptions(&mut eng, "parted_p1"), "{fillfactor=90}");
}

#[test]
fn v271_oids_option_accept_off_only_at_create() {
    let mut eng = engine();
    // PG19 acceptOidsOff: WITH (oids = false) is silently dropped
    // and never stored; other options in the same list still land.
    ok(
        &mut eng,
        "create table oidt (a int) with (oids = false, fillfactor = 30)",
    );
    assert_eq!(reloptions(&mut eng, "oidt"), "{fillfactor=30}");
    ok(&mut eng, "create table oidt2 (a int) with (oids = off)");
    assert_eq!(reloptions(&mut eng, "oidt2"), "NULL");
    // oids = true (and the bare form, which defGetBoolean reads as
    // true) error 0A000; a non-boolean value is a 42601.
    assert_eq!(
        err(&mut eng, "create table oidt3 (a int) with (oids = true)").code,
        "0A000"
    );
    assert_eq!(
        err(&mut eng, "create table oidt3 (a int) with (oids)").code,
        "0A000"
    );
    assert_eq!(
        err(&mut eng, "create table oidt3 (a int) with (oids = 2)").code,
        "42601"
    );
    // ALTER takes the acceptOidsOff = false path: oids is not in
    // the kind table, so it stays an unrecognized parameter.
    assert_eq!(
        err(&mut eng, "alter table oidt set (oids = false)").code,
        "22023"
    );
}
