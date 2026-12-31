/// v2.70: ALTER_TABLE RESIDUE cluster D (ALTER INDEX attach/detach
/// partition family). Ground truth: PG19 indexcmds.c ChooseIndexName
/// + DefineIndex recursion, tablecmds.c ATExecAttachPartition
/// default-partition validation, indexing.sql / alter_table.sql /
/// replica_identity.sql expected outputs.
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

#[test]
fn v270_d1_child_pk_index_gets_pg_name() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table part_attmp (a int primary key) partition by range (a)",
    );
    ok(
        &mut eng,
        "create table part_attmp1 partition of part_attmp for values from (0) to (100)",
    );
    // PG: the child's PK index is part_attmp1_pkey, not
    // part_attmp1_part_attmp_pkey.
    assert_eq!(
        rows(
            &mut eng,
            "select relname from pg_class where relname like 'part_attmp%' order by relname"
        ),
        vec![
            vec!["part_attmp".to_string()],
            vec!["part_attmp1".to_string()],
            vec!["part_attmp1_pkey".to_string()],
            vec!["part_attmp_pkey".to_string()],
        ]
    );
    ok(
        &mut eng,
        "alter index part_attmp1_pkey rename to part_attmp1_index",
    );
    // The renamed child follows the parent on DROP (partition link
    // rename fix riding D1).
    ok(&mut eng, "alter table part_attmp1 rename to part_at2tmp1");
    ok(&mut eng, "alter table part_attmp rename to part_at2tmp");
    ok(&mut eng, "drop table part_at2tmp");
}

#[test]
fn v270_d1_child_unique_index_and_constraint_names() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table at_partitioned (id int, name varchar(64), unique (id, name)) partition by range (id)",
    );
    ok(
        &mut eng,
        "create table at_partitioned_0 partition of at_partitioned for values from (0) to (1000)",
    );
    // PG: child constraint AND index are both
    // at_partitioned_0_id_name_key.
    ok(
        &mut eng,
        "comment on constraint at_partitioned_0_id_name_key on at_partitioned_0 is 'child 0 constraint'",
    );
    ok(
        &mut eng,
        "comment on index at_partitioned_0_id_name_key is 'child 0 index'",
    );
    assert_eq!(
        rows(
            &mut eng,
            "select conname from pg_constraint where conname like 'at_partitioned%' order by conname"
        ),
        vec![
            vec!["at_partitioned_0_id_name_key".to_string()],
            vec!["at_partitioned_id_name_key".to_string()],
        ]
    );
}

#[test]
fn v270_d1_custom_named_constraint_keeps_name_on_child() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table cp (a int, constraint cp_pk primary key (a)) partition by range (a)",
    );
    ok(
        &mut eng,
        "create table cp1 partition of cp for values from (0) to (100)",
    );
    // Explicitly named PK keeps its constraint name on the child;
    // the backing index is the PG child name {child}_pkey.
    assert_eq!(
        rows(
            &mut eng,
            "select relname from pg_class where relname like 'cp%' order by relname"
        ),
        vec![
            vec!["cp".to_string()],
            vec!["cp1".to_string()],
            vec!["cp1_pkey".to_string()],
            vec!["cp_pk".to_string()],
        ]
    );
}

#[test]
fn v270_d1_only_add_pk_does_not_propagate() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table ri4 (id integer not null) partition by list (id)",
    );
    ok(&mut eng, "create table ri4_1 (id integer not null)");
    ok(
        &mut eng,
        "alter table only ri4 attach partition ri4_1 for values in (1)",
    );
    ok(
        &mut eng,
        "alter table only ri4 add constraint ri4_pkey primary key (id)",
    );
    // The child may add its own PK (no 42P16 from a propagated clone).
    ok(
        &mut eng,
        "alter table only ri4_1 add constraint ri4_1_pkey primary key (id)",
    );
    ok(&mut eng, "alter index ri4_pkey attach partition ri4_1_pkey");
}

#[test]
fn v270_d2_cic_failure_leaves_invalid_index() {
    let mut eng = engine();
    ok(&mut eng, "create table ci (a int, b int)");
    ok(&mut eng, "insert into ci values (1, 0)");
    let e = err(&mut eng, "create index concurrently on ci ((a/b))");
    assert_eq!(e.code, "22012");
    // The invalid leftover exists and reads indisvalid=f.
    assert_eq!(
        rows(
            &mut eng,
            "select relname, indisvalid from pg_class join pg_index on indexrelid = oid where relname = 'ci_expr_idx'"
        ),
        vec![vec!["ci_expr_idx".to_string(), "f".to_string()]]
    );
    // REINDEX while the bad row remains fails and keeps it invalid.
    let e = err(&mut eng, "reindex index concurrently ci_expr_idx");
    assert_eq!(e.code, "22012");
    // Fix the row; REINDEX now succeeds and validates the index.
    ok(&mut eng, "delete from ci where b = 0");
    ok(&mut eng, "reindex index concurrently ci_expr_idx");
    assert_eq!(
        rows(
            &mut eng,
            "select indisvalid from pg_class join pg_index on indexrelid = oid where relname = 'ci_expr_idx'"
        ),
        vec![vec!["t".to_string()]]
    );
    // A non-concurrent CREATE INDEX failure leaves nothing behind.
    ok(&mut eng, "insert into ci values (2, 0)");
    let e = err(&mut eng, "create index ci2_expr_idx on ci ((a/b))");
    assert_eq!(e.code, "22012");
    assert_eq!(
        rows(
            &mut eng,
            "select count(*) from pg_class where relname = 'ci2_expr_idx'"
        ),
        vec![vec!["0".to_string()]]
    );
}

#[test]
fn v270_d3_attach_validates_default_partition_subtree() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table part_5 (a int, b text) partition by list (b)",
    );
    ok(
        &mut eng,
        "create table part5_def partition of part_5 default partition by list (a)",
    );
    ok(
        &mut eng,
        "create table part5_def_p1 partition of part5_def for values in (5)",
    );
    ok(&mut eng, "insert into part5_def_p1 values (5, 'y')");
    ok(&mut eng, "create table part5_p1 (like part_5)");
    // The violating row lives in the default partition's LEAF; PG
    // errors 23514 naming that leaf.
    let e = err(
        &mut eng,
        "alter table part_5 attach partition part5_p1 for values in ('y')",
    );
    assert_eq!(e.code, "23514");
    assert!(
        e.message.contains("\"part5_def_p1\""),
        "error names the leaf: {}",
        e.message
    );
    ok(&mut eng, "delete from part5_def_p1 where b = 'y'");
    ok(
        &mut eng,
        "alter table part_5 attach partition part5_p1 for values in ('y')",
    );
}
