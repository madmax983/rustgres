/// v2.69: ALTER_TABLE RESIDUE cluster B (SET DATA TYPE / column-type
/// error paths). Ground truth: PG19 src/test/regress/sql/
/// alter_table.sql (another USING section, recur1 containment
/// section, test_storage SET STORAGE section, fail_part COLLATE
/// section) + heap.c CheckAttributeType + tablecmds.c.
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

fn err_code(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Ok(_) => panic!("{sql} unexpectedly succeeded"),
        Err(e) => e.code.to_string(),
    }
}

fn srows(v: Vec<Vec<&str>>) -> Vec<Vec<String>> {
    v.into_iter()
        .map(|r| r.into_iter().map(|s| s.to_string()).collect())
        .collect()
}

/// B1: every USING of a multi-action ALTER TABLE is evaluated
/// against the ORIGINAL row (PG19's single rewrite over the
/// original tupdesc).
#[test]
fn v269_multi_action_using_reads_original_row() {
    let mut eng = engine();
    ok(&mut eng, "create table another (f1 int, f2 text, f3 text)");
    ok(&mut eng, "insert into another values (1, 'one', 'uno')");
    ok(&mut eng, "insert into another values (2, 'two', 'due')");
    ok(
        &mut eng,
        "alter table another \
           alter f1 type text using f2 || ' and ' || f3 || ' more', \
           alter f2 type bigint using f1 * 10, \
           drop column f3",
    );
    assert_eq!(
        rows(&mut eng, "select * from another"),
        srows(vec![
            vec!["one and uno more", "10"],
            vec!["two and due more", "20"],
        ])
    );
}

/// B2: recursive rowtype containment is 42P16 on ADD COLUMN (direct,
/// array, domain-over, and via another composite), while CREATE
/// DOMAIN over a table rowtype array is legal.
#[test]
fn v269_recursive_rowtype_containment() {
    let mut eng = engine();
    ok(&mut eng, "create temp table recur1 (f1 int)");
    assert_eq!(
        err_code(&mut eng, "alter table recur1 add column f2 recur1"),
        "42P16"
    );
    assert_eq!(
        err_code(&mut eng, "alter table recur1 add column f2 recur1[]"),
        "42P16"
    );
    ok(&mut eng, "create domain array_of_recur1 as recur1[]");
    assert_eq!(
        err_code(&mut eng, "alter table recur1 add column f2 array_of_recur1"),
        "42P16"
    );
    ok(&mut eng, "create temp table recur2 (f1 int, f2 recur1)");
    assert_eq!(
        err_code(&mut eng, "alter table recur1 add column f2 recur2"),
        "42P16"
    );
    ok(&mut eng, "alter table recur1 add column f2 int");
    assert_eq!(
        err_code(&mut eng, "alter table recur1 alter column f2 type recur2"),
        "42P16"
    );
}

/// B4a: a column declared STORAGE PLAIN at CREATE TABLE really is
/// PLAIN in col_storage (the parser used to validate and drop it).
#[test]
fn v269_create_table_column_storage_plain_is_stored() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table test_storage (a text, c text storage plain)",
    );
    let t = eng
        .db
        .find_table("test_storage", &eng.take_snapshot(), &[9], 0)
        .unwrap()
        .clone();
    assert_eq!(
        t.col_storage,
        vec![
            crate::storage::toast_storage::EXTENDED,
            crate::storage::toast_storage::PLAIN,
        ]
    );
}

/// B4b: the toast lifecycle — volatile-default ADD COLUMN rewrite
/// drops the toast link when every column is PLAIN; SET STORAGE
/// DEFAULT re-adds it (re-linking the existing toast table).
#[test]
fn v269_toast_drop_and_readd() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table test_storage (a text, c text storage plain)",
    );
    let has_toast = |eng: &mut Engine| {
        rows(
            eng,
            "select reltoastrelid <> 0 from pg_class where oid = 'test_storage'::regclass",
        )
    };
    assert_eq!(has_toast(&mut eng), srows(vec![vec!["t"]]));
    ok(
        &mut eng,
        "alter table test_storage alter a set storage plain",
    );
    ok(
        &mut eng,
        "alter table test_storage add b int default random()::int",
    );
    assert_eq!(has_toast(&mut eng), srows(vec![vec!["f"]]));
    ok(
        &mut eng,
        "alter table test_storage alter a set storage default",
    );
    assert_eq!(has_toast(&mut eng), srows(vec![vec!["t"]]));
}

/// B5a: ALTER COLUMN TYPE ... COLLATE parses and applies.
#[test]
fn v269_alter_type_collate() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create table fail_part (b char(3), a int not null)",
    );
    ok(
        &mut eng,
        "alter table fail_part alter b type char(2) collate \"POSIX\"",
    );
    let t = eng
        .db
        .find_table("fail_part", &eng.take_snapshot(), &[9], 0)
        .unwrap()
        .clone();
    assert_eq!(t.col_collation(0), Some("POSIX"));
    // SET DATA TYPE spelled-out form accepts COLLATE too.
    ok(
        &mut eng,
        "alter table fail_part alter b set data type char(3) collate \"C\"",
    );
    let t = eng
        .db
        .find_table("fail_part", &eng.take_snapshot(), &[9], 0)
        .unwrap()
        .clone();
    assert_eq!(t.col_collation(0), Some("C"));
}

/// B5b: a plain table created under the name of a dropped typed
/// table does not inherit its typed status.
#[test]
fn v269_plain_create_clears_stale_typed_entry() {
    let mut eng = engine();
    ok(&mut eng, "create type mytype as (a int)");
    ok(&mut eng, "create table fail_part of mytype");
    ok(&mut eng, "drop type mytype cascade");
    ok(
        &mut eng,
        "create table fail_part (b char(3), a int not null)",
    );
    ok(
        &mut eng,
        "alter table fail_part alter b type char(2) collate \"POSIX\"",
    );
}
