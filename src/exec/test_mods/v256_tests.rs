/// v2.56: GENERATED_VIRTUAL — PG19 virtual generated columns:
/// the restriction family (UNIQUE / PK / FK / domain / user types /
/// partition key), write-NULL + scan-recompute semantics, SET /
/// DROP EXPRESSION revalidation and guards, whole-row CHECKs,
/// tableoid generation expressions, UPDATE SET gen = DEFAULT,
/// COPY default column lists, information_schema generation
/// reporting, BEFORE-trigger generated recompute (item 14), rule
/// NEW-image recompute (item 13), and RETURNING old/new.
/// Ground truth: PG19 generated_virtual / generated_stored
/// regression suites. Scope: hidden_files/v256/scope.md.
use super::*;
use crate::sql::parse_statement;

fn engine() -> Engine {
    Engine::new()
}

fn run_x(eng: &mut Engine, sql: &str, xid: u64) -> Result<ExecResult, ExecError> {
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
        session: 0,
        role: "postgres",
        read_only: false,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    execute(eng, &mut ctx, &stmt)
}

fn run(eng: &mut Engine, sql: &str) -> Result<ExecResult, ExecError> {
    run_x(eng, sql, 9)
}

fn ok(eng: &mut Engine, sql: &str) {
    match run(eng, sql) {
        Ok(_) => {}
        Err(e) => panic!("{sql} -> {} {}", e.code, e.message),
    }
}

fn col(eng: &mut Engine, sql: &str, idx: usize) -> Vec<String> {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) | Ok(ExecResult::Dml { rows, .. }) => rows
            .iter()
            .map(|r| r[idx].to_text().unwrap_or("NULL".to_string()))
            .collect(),
        Ok(other) => panic!("{sql} -> {other:?}"),
        Err(e) => panic!("{sql} -> {} {}", e.code, e.message),
    }
}

fn one(eng: &mut Engine, sql: &str) -> String {
    col(eng, sql, 0).into_iter().next().unwrap()
}

fn err_code(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Err(e) => e.code.to_string(),
        Ok(other) => panic!("{sql} -> {other:?}, expected error"),
    }
}

fn err_msg(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Err(e) => e.message.clone(),
        Ok(other) => panic!("{sql} -> {other:?}, expected error"),
    }
}

#[test]
fn v256_virtual_unique_pk_rejected() {
    let mut eng = engine();
    assert_eq!(
        err_msg(
            &mut eng,
            "CREATE TABLE t1 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, UNIQUE (b))"
        ),
        "unique constraints on virtual generated columns are not supported"
    );
    assert_eq!(
        err_msg(
            &mut eng,
            "CREATE TABLE t2 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, PRIMARY KEY (b))"
        ),
        "primary keys on virtual generated columns are not supported"
    );
    // Stored generated columns accept both.
    ok(
        &mut eng,
        "CREATE TABLE t3 (a int, b int GENERATED ALWAYS AS (a * 2) STORED, UNIQUE (b))",
    );
    // ADD CONSTRAINT form is rejected too.
    ok(
        &mut eng,
        "CREATE TABLE t4 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    assert_eq!(err_code(&mut eng, "ALTER TABLE t4 ADD UNIQUE (b)"), "0A000");
    assert_eq!(
        err_code(&mut eng, "ALTER TABLE t4 ADD PRIMARY KEY (b)"),
        "0A000"
    );
}

#[test]
fn v256_virtual_fk_rejected_and_action_check() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE p (a int PRIMARY KEY)");
    // FK over a virtual generated column: 0A000 ban.
    assert_eq!(
        err_msg(
            &mut eng,
            "CREATE TABLE c1 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, \
             FOREIGN KEY (b) REFERENCES p)"
        ),
        "foreign key constraints on virtual generated columns are not supported"
    );
    // The action check (42601) precedes the virtual ban and also
    // applies to stored generated columns.
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TABLE c2 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, \
             FOREIGN KEY (b) REFERENCES p ON UPDATE CASCADE)"
        ),
        "42601"
    );
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TABLE c3 (a int, b int GENERATED ALWAYS AS (a * 2) STORED, \
             FOREIGN KEY (b) REFERENCES p ON DELETE SET NULL)"
        ),
        "42601"
    );
    // A plain FK over a stored generated column is fine.
    ok(
        &mut eng,
        "CREATE TABLE c4 (a int, b int GENERATED ALWAYS AS (a * 2) STORED, \
         FOREIGN KEY (b) REFERENCES p)",
    );
}

#[test]
fn v256_virtual_domain_and_user_types_rejected() {
    let mut eng = engine();
    ok(&mut eng, "CREATE DOMAIN dpos AS int CHECK (VALUE > 0)");
    assert_eq!(
        err_msg(
            &mut eng,
            "CREATE TABLE t1 (a int, b dpos GENERATED ALWAYS AS (a * 2) VIRTUAL)"
        ),
        "virtual generated column \"b\" cannot have a domain type"
    );
    // The same column STORED is fine.
    ok(
        &mut eng,
        "CREATE TABLE t2 (a int, b dpos GENERATED ALWAYS AS (a * 2) STORED)",
    );
    // A generation expression reading a domain-typed column.
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TABLE t3 (a dpos, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)"
        ),
        "0A000"
    );
    // A user-defined (immutable) function: virtual rejects,
    // stored accepts.
    ok(
        &mut eng,
        "CREATE FUNCTION dbl(x int) RETURNS int AS $$ BEGIN RETURN x * 2; END $$ \
         LANGUAGE plpgsql IMMUTABLE",
    );
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TABLE t4 (a int, b int GENERATED ALWAYS AS (dbl(a)) VIRTUAL)"
        ),
        "0A000"
    );
    ok(
        &mut eng,
        "CREATE TABLE t5 (a int, b int GENERATED ALWAYS AS (dbl(a)) STORED)",
    );
}

#[test]
fn v256_partition_key_gen_rejected() {
    let mut eng = engine();
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TABLE tp (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL) \
             PARTITION BY RANGE (b)"
        ),
        "0A000"
    );
    // Stored generated columns are banned from the key too.
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TABLE tp2 (a int, b int GENERATED ALWAYS AS (a * 2) STORED) \
             PARTITION BY RANGE (b)"
        ),
        "0A000"
    );
    ok(
        &mut eng,
        "CREATE TABLE tp3 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL) \
         PARTITION BY RANGE (a)",
    );
}

#[test]
fn v256_virtual_write_null_scan_recompute() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    ok(&mut eng, "INSERT INTO t VALUES (21)");
    assert_eq!(one(&mut eng, "SELECT b FROM t"), "42");
    // An overflowing expression inserts fine (NULL stored) and the
    // error surfaces on read, like PG.
    ok(
        &mut eng,
        "CREATE TABLE big (a int, b bigint GENERATED ALWAYS AS (a * 1000000000000) VIRTUAL)",
    );
    ok(&mut eng, "INSERT INTO big VALUES (10000000)");
    assert_eq!(err_code(&mut eng, "SELECT b FROM big"), "22003");
}

#[test]
fn v256_drop_expression_on_virtual() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    let e = run(&mut eng, "ALTER TABLE t ALTER COLUMN b DROP EXPRESSION")
        .expect_err("virtual DROP EXPRESSION must fail");
    assert_eq!(e.code, "0A000");
    assert_eq!(
        e.message,
        "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns"
    );
    // Stored drops fine and materializes the values.
    ok(
        &mut eng,
        "CREATE TABLE s (a int, b int GENERATED ALWAYS AS (a * 2) STORED)",
    );
    ok(&mut eng, "INSERT INTO s VALUES (3)");
    ok(&mut eng, "ALTER TABLE s ALTER COLUMN b DROP EXPRESSION");
    assert_eq!(one(&mut eng, "SELECT b FROM s"), "6");
    ok(&mut eng, "INSERT INTO s VALUES (4, 100)");
    assert_eq!(one(&mut eng, "SELECT b FROM s WHERE a = 4"), "100");
}

#[test]
fn v256_set_expression_revalidation() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, \
         CHECK (b < 100))",
    );
    ok(&mut eng, "INSERT INTO t VALUES (30)");
    // a * 100 = 3000 violates the CHECK: 23514.
    assert_eq!(
        err_code(
            &mut eng,
            "ALTER TABLE t ALTER COLUMN b SET EXPRESSION AS (a * 100)"
        ),
        "23514"
    );
    // a * 3 = 90 satisfies it.
    ok(
        &mut eng,
        "ALTER TABLE t ALTER COLUMN b SET EXPRESSION AS (a * 3)",
    );
    assert_eq!(one(&mut eng, "SELECT b FROM t"), "90");
    // NOT NULL revalidation: 23502.
    ok(
        &mut eng,
        "CREATE TABLE tn (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL NOT NULL)",
    );
    ok(&mut eng, "INSERT INTO tn VALUES (1)");
    assert_eq!(
        err_code(
            &mut eng,
            "ALTER TABLE tn ALTER COLUMN b SET EXPRESSION AS (NULLIF(a, 1))"
        ),
        "23502"
    );
}

#[test]
fn v256_update_set_gen_default() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    ok(&mut eng, "INSERT INTO t VALUES (5)");
    ok(&mut eng, "UPDATE t SET b = DEFAULT");
    assert_eq!(one(&mut eng, "SELECT b FROM t"), "10");
    // A non-DEFAULT assignment is still 428C9.
    assert_eq!(err_code(&mut eng, "UPDATE t SET b = 3"), "428C9");
}

#[test]
fn v256_tableoid_gen_expr() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b oid GENERATED ALWAYS AS (tableoid) VIRTUAL)",
    );
    ok(&mut eng, "INSERT INTO t VALUES (1)");
    assert_eq!(one(&mut eng, "SELECT b = 't'::regclass FROM t"), "t");
    // Other system columns stay banned (42P10).
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TABLE t2 (a int, b text GENERATED ALWAYS AS (ctid::text) VIRTUAL)"
        ),
        "42P10"
    );
}

#[test]
fn v256_wholerow_check() {
    let mut eng = engine();
    // Inline whole-row CHECK at CREATE TABLE.
    ok(
        &mut eng,
        "CREATE TABLE wr (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, \
         CHECK (wr IS NOT NULL))",
    );
    ok(&mut eng, "INSERT INTO wr VALUES (1)");
    // ADD CONSTRAINT whole-row CHECK.
    ok(
        &mut eng,
        "CREATE TABLE wr2 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    ok(
        &mut eng,
        "ALTER TABLE wr2 ADD CONSTRAINT c1 CHECK (wr2 IS NOT NULL)",
    );
    ok(&mut eng, "INSERT INTO wr2 VALUES (2)");
    assert_eq!(one(&mut eng, "SELECT b FROM wr2"), "4");
}

#[test]
fn v256_copy_default_columns_exclude_generated() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, c text)",
    );
    let snap = eng.take_snapshot();
    let n = copy_ncols(&eng, &snap, 9, 0, "t", &None).unwrap();
    assert_eq!(n, 2);
    let names = copy_column_names(&eng, &snap, 9, 0, "t", &None).unwrap();
    assert_eq!(names, vec!["a".to_string(), "c".to_string()]);
    // An explicit list naming the generated column is 42P10.
    let e = copy_ncols(&eng, &snap, 9, 0, "t", &Some(vec!["b".to_string()]))
        .expect_err("explicit generated column must fail");
    assert_eq!(e.code, "42P10");
}

#[test]
fn v256_info_schema_generation() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL, \
         c int GENERATED ALWAYS AS (55) STORED)",
    );
    assert_eq!(
        col(
            &mut eng,
            "SELECT is_generated FROM information_schema.columns \
             WHERE table_name = 't' ORDER BY column_name",
            0
        ),
        vec!["NEVER", "ALWAYS", "ALWAYS"]
    );
    assert_eq!(
        one(
            &mut eng,
            "SELECT generation_expression FROM information_schema.columns \
             WHERE table_name = 't' AND column_name = 'b'"
        ),
        "(a * 2)"
    );
    // column_column_usage: b depends on a; c depends on nothing.
    assert_eq!(
        col(
            &mut eng,
            "SELECT column_name || '>' || dependent_column \
             FROM information_schema.column_column_usage WHERE table_name = 't'",
            0
        ),
        vec!["a>b"]
    );
    // pg_attribute attgenerated.
    assert_eq!(
        col(
            &mut eng,
            "SELECT attgenerated FROM pg_attribute \
             WHERE attrelid = 't'::regclass AND attnum > 0 ORDER BY attnum",
            0
        ),
        vec!["", "v", "s"]
    );
}

#[test]
fn v256_before_trigger_gen_recompute() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) STORED)",
    );
    ok(
        &mut eng,
        "CREATE FUNCTION tf() RETURNS trigger AS $$\n\
         BEGIN NEW.a := 10; NEW.b := 300; RETURN NEW; END\n\
         $$ LANGUAGE plpgsql",
    );
    ok(
        &mut eng,
        "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tf()",
    );
    ok(&mut eng, "INSERT INTO t VALUES (1)");
    // The trigger's NEW.b = 300 is discarded: b = a * 2 = 20.
    assert_eq!(one(&mut eng, "SELECT a || ',' || b FROM t"), "10,20");
}

#[test]
fn v256_returning_old_new() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE t (a int PRIMARY KEY, b int)");
    ok(&mut eng, "INSERT INTO t VALUES (1, 100)");
    assert_eq!(
        one(
            &mut eng,
            "UPDATE t SET b = 200 RETURNING old.b || ',' || new.b"
        ),
        "100,200"
    );
    assert_eq!(
        col(&mut eng, "UPDATE t SET b = 300 RETURNING old.*", 1),
        vec!["200"]
    );
    assert_eq!(one(&mut eng, "DELETE FROM t RETURNING old.b"), "300");
    ok(&mut eng, "INSERT INTO t VALUES (2, 400)");
    // new.* on DELETE is all NULL.
    assert_eq!(one(&mut eng, "DELETE FROM t RETURNING new.b IS NULL"), "t");
}

#[test]
fn v256_returning_stored_gen_recomputed() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int PRIMARY KEY, b int GENERATED ALWAYS AS (a * 2) STORED)",
    );
    ok(&mut eng, "INSERT INTO t VALUES (2)");
    // The RETURNING new image carries the recomputed stored
    // value, not the pre-update stored cell.
    assert_eq!(
        one(
            &mut eng,
            "UPDATE t SET a = 3 RETURNING old.b || ',' || new.b"
        ),
        "4,6"
    );
}

#[test]
fn v256_attach_gen_agreement() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE p (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL) \
         PARTITION BY RANGE (a)",
    );
    ok(&mut eng, "CREATE TABLE c1 (a int, b int)");
    assert_eq!(
        err_msg(
            &mut eng,
            "ALTER TABLE p ATTACH PARTITION c1 FOR VALUES FROM (0) TO (10)"
        ),
        "column \"b\" in child table must be a generated column"
    );
    ok(
        &mut eng,
        "CREATE TABLE c2 (a int, b int GENERATED ALWAYS AS (a * 3) VIRTUAL)",
    );
    ok(
        &mut eng,
        "ALTER TABLE p ATTACH PARTITION c2 FOR VALUES FROM (0) TO (10)",
    );
    ok(&mut eng, "INSERT INTO p VALUES (4)");
    // The child's own expression (a * 3) drives its rows.
    assert_eq!(one(&mut eng, "SELECT b FROM c2"), "12");
    assert_eq!(one(&mut eng, "SELECT b FROM p"), "8");
}

#[test]
fn v256_alter_type_gen_guards() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (a int, x int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    // Retyping a column used by a generation expression: 0A000.
    let e = run(&mut eng, "ALTER TABLE t ALTER COLUMN a TYPE text")
        .expect_err("used-by-generated must fail");
    assert_eq!(e.code, "0A000");
    assert_eq!(
        e.message,
        "cannot alter type of a column used by a generated column"
    );
    // USING on a generated column: 0A000.
    assert_eq!(
        err_code(
            &mut eng,
            "ALTER TABLE t ALTER COLUMN x TYPE numeric USING (x * 2)"
        ),
        "0A000"
    );
    // DROP DEFAULT on a generated column: 0A000.
    assert_eq!(
        err_msg(&mut eng, "ALTER TABLE t ALTER COLUMN x DROP DEFAULT"),
        "column \"x\" of relation \"t\" is a generated column"
    );
}

#[test]
fn v256_upsert_store_image_has_computed_gen() {
    // gtest34 shape: the ON CONFLICT DO UPDATE store image must
    // carry the recomputed generated cells — a later statement
    // reading the target's generated column in its SET clause
    // sees the current value, not the previous version's.
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE t (id int PRIMARY KEY, a int, c int GENERATED ALWAYS AS (a * 10) VIRTUAL)",
    );
    ok(&mut eng, "INSERT INTO t VALUES (1, 5)");
    assert_eq!(
        one(
            &mut eng,
            "INSERT INTO t VALUES (1, 7) ON CONFLICT (id) DO UPDATE SET a = excluded.c RETURNING c"
        ),
        "700"
    );
    assert_eq!(
        one(
            &mut eng,
            "INSERT INTO t VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET a = t.c + excluded.c RETURNING a"
        ),
        "720"
    );
}
