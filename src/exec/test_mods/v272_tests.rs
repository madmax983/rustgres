/// v2.72: ALTER_TABLE RESIDUE cluster G — FK-cascade error-timing
/// family. Roots landed:
///  1. pg_trigger RI rows: only NO ACTION action triggers inherit
///     the constraint's deferrability (PG19 tablecmds.c
///     createForeignKeyActionTriggers: the action triggers are
///     created with the constraint's flags only for the noaction
///     pair; restrict/cascade/set-null/set-default action triggers
///     are always non-deferrable), and tgfoid renders the quoted
///     RI function names via regproc (procs 1644-1655).
///  2. pg_trigger temp-shadowing dedupe: a temp table shadowing a
///     public namesake resolved twice in the scan (24 rows for 12).
///  3. FK check timing: a plain INSERT's child-side check runs
///     AFTER the statement's AFTER INSERT triggers (PG19's RI check
///     is itself an AFTER ROW trigger), so trigger-provisioned
///     parent rows are visible to it.
///  4. Cross-type FK key coercion: the check casts the child key to
///     the referenced type through the implicit cast, INVOKING a
///     function cast (side effects included, exactly once per
///     checked row), mirroring ri_triggers.c's use of the cast in
///     the check's scan keys. Deferred flush coerces the same way.
///  5. subst_expr field-access chains rooted at a Record-valued
///     parameter resolve against the value ((NEW.k).v in trigger
///     bodies, $1.v / (k).v in SQL function bodies, nested plpgsql
///     record reads) — param_literal degrades Records to NULL, so
///     every such access silently read NULL.
///  6. Deferred FK check at COMMIT in a read-only transaction:
///     the check locks the matched referenced row FOR KEY SHARE,
///     which fails 25006 unless the referenced table is temporary
///     (foreign_key.sql fp_fk_ro).
use super::*;

fn engine() -> Engine {
    let mut eng = Engine::new();
    eng.txns.next_xid = 1_000_000;
    eng
}

static NEXT_XID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(72000);

fn run_x(eng: &mut Engine, sql: &str, read_only: bool) -> Result<ExecResult, ExecError> {
    let xid = NEXT_XID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let stmt = crate::sql::parse_statement(sql).expect("parses");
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
        read_only,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    execute(eng, &mut ctx, &stmt)
}

fn run(eng: &mut Engine, sql: &str) -> Result<ExecResult, ExecError> {
    run_x(eng, sql, false)
}

fn ok(eng: &mut Engine, sql: &str) {
    run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message));
}

fn err(eng: &mut Engine, sql: &str) -> ExecError {
    run(eng, sql).expect_err(&format!("{sql} should fail"))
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

/// Fire the session's deferred queue, as COMMIT would.
fn flush_x(eng: &mut Engine, read_only: bool) -> Result<(), ExecError> {
    let xid = NEXT_XID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
        read_only,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    flush_deferred_fk(eng, &mut ctx, None)
}

#[test]
fn v272_ri_trigger_deferrability_and_regproc() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TEMP TABLE pktable (ptest1 int primary key)",
    );
    ok(&mut eng, "CREATE TEMP TABLE fktable (ftest1 int)");
    ok(
        &mut eng,
        "ALTER TABLE fktable ADD CONSTRAINT fkdd FOREIGN KEY (ftest1) REFERENCES pktable \
         ON DELETE CASCADE ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED",
    );
    ok(
        &mut eng,
        "ALTER TABLE fktable ADD CONSTRAINT fknd FOREIGN KEY (ftest1) REFERENCES pktable \
         ON DELETE CASCADE ON UPDATE NO ACTION NOT DEFERRABLE",
    );
    // Parent side: cascade action triggers are NEVER deferrable,
    // even under a DEFERRABLE INITIALLY DEFERRED constraint; the
    // NO ACTION update trigger inherits the constraint's flags.
    let got = rows(
        &mut eng,
        "SELECT conname, tgfoid::regproc, tgtype, tgdeferrable, tginitdeferred \
         FROM pg_trigger JOIN pg_constraint con ON con.oid = tgconstraint \
         WHERE tgrelid = 'pktable'::regclass ORDER BY 1, 2",
    );
    let want: Vec<Vec<String>> = [
        ["fkdd", "\"RI_FKey_cascade_del\"", "9", "f", "f"],
        ["fkdd", "\"RI_FKey_cascade_upd\"", "17", "f", "f"],
        ["fknd", "\"RI_FKey_cascade_del\"", "9", "f", "f"],
        ["fknd", "\"RI_FKey_noaction_upd\"", "17", "f", "f"],
    ]
    .iter()
    .map(|r| r.iter().map(|s| s.to_string()).collect())
    .collect();
    assert_eq!(got, want);
    // Child side: check triggers inherit the constraint verbatim.
    let got = rows(
        &mut eng,
        "SELECT conname, tgfoid::regproc, tgdeferrable, tginitdeferred \
         FROM pg_trigger JOIN pg_constraint con ON con.oid = tgconstraint \
         WHERE tgrelid = 'fktable'::regclass AND conname = 'fkdd' ORDER BY 2",
    );
    let want: Vec<Vec<String>> = [
        ["fkdd", "\"RI_FKey_check_ins\"", "t", "t"],
        ["fkdd", "\"RI_FKey_check_upd\"", "t", "t"],
    ]
    .iter()
    .map(|r| r.iter().map(|s| s.to_string()).collect())
    .collect();
    assert_eq!(got, want);
}

#[test]
fn v272_pg_trigger_temp_shadow_not_doubled() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE pktable (ptest1 int primary key)");
    ok(
        &mut eng,
        "CREATE TABLE fktable (ftest1 int references pktable)",
    );
    ok(
        &mut eng,
        "CREATE TEMP TABLE pktable (ptest1 int primary key)",
    );
    ok(&mut eng, "CREATE TEMP TABLE fktable (ftest1 int)");
    ok(
        &mut eng,
        "ALTER TABLE fktable ADD CONSTRAINT fknd FOREIGN KEY (ftest1) REFERENCES pktable \
         ON DELETE CASCADE ON UPDATE NO ACTION NOT DEFERRABLE",
    );
    // The temp fktable shadows the public one; its RI rows must be
    // emitted exactly once (the pre-fix scan produced each twice).
    let got = rows(
        &mut eng,
        "SELECT conname, tgfoid::regproc FROM pg_trigger \
         JOIN pg_constraint con ON con.oid = tgconstraint \
         WHERE tgrelid = 'pktable'::regclass AND conname = 'fknd' ORDER BY 2",
    );
    assert_eq!(got.len(), 2, "expected 2 RI rows, got {got:?}");
}

#[test]
fn v272_sql_function_record_field_access() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TYPE lookup_key AS (v int)");
    ok(
        &mut eng,
        "CREATE FUNCTION lk_sql(k lookup_key) RETURNS int LANGUAGE SQL AS $$ SELECT $1.v $$",
    );
    ok(
        &mut eng,
        "CREATE FUNCTION lk_named(k lookup_key) RETURNS int LANGUAGE SQL AS $$ SELECT (k).v $$",
    );
    assert_eq!(rows(&mut eng, "SELECT lk_sql(ROW(5)::lookup_key)"), [["5"]]);
    assert_eq!(
        rows(&mut eng, "SELECT lk_named(ROW(5)::lookup_key)"),
        [["5"]]
    );
}

#[test]
fn v272_composite_fk_coercion_pass_and_fail() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TYPE lookup_key AS (v int)");
    ok(
        &mut eng,
        "CREATE FUNCTION lk_to_int(k lookup_key) RETURNS int LANGUAGE SQL AS $$ SELECT $1.v $$",
    );
    ok(
        &mut eng,
        "CREATE CAST (lookup_key AS int) WITH FUNCTION lk_to_int(lookup_key) AS IMPLICIT",
    );
    ok(&mut eng, "CREATE TABLE pk (a int PRIMARY KEY)");
    ok(&mut eng, "INSERT INTO pk VALUES (2)");
    ok(
        &mut eng,
        "CREATE TABLE fk (k lookup_key, FOREIGN KEY (k) REFERENCES pk (a))",
    );
    // The cast extracts 2 -> present; 9 -> absent (a NULL-returning
    // cast would silently skip the check and let both through).
    ok(&mut eng, "INSERT INTO fk VALUES (ROW(2)::lookup_key)");
    let e = err(&mut eng, "INSERT INTO fk VALUES (ROW(9)::lookup_key)");
    assert_eq!(e.code, "23503");
}

#[test]
fn v272_fk_check_runs_after_after_triggers() {
    // PG19: the RI check is an AFTER ROW trigger; a user AFTER
    // trigger (alphabetically earlier) that provisions the parent
    // row makes the check pass (foreign_key.sql fp_fk_cci shape).
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE pk (a int PRIMARY KEY)");
    ok(
        &mut eng,
        "CREATE TABLE fk (a int, FOREIGN KEY (a) REFERENCES pk (a))",
    );
    ok(
        &mut eng,
        "CREATE FUNCTION provision() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO pk VALUES (NEW.a); RETURN NEW; END; $$",
    );
    ok(
        &mut eng,
        "CREATE TRIGGER aaa_provision AFTER INSERT ON fk FOR EACH ROW \
         EXECUTE FUNCTION provision()",
    );
    ok(&mut eng, "INSERT INTO fk VALUES (1)");
    assert_eq!(rows(&mut eng, "SELECT count(*) FROM pk"), [["1"]]);
}

#[test]
fn v272_trigger_new_composite_field_access() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TYPE lookup_key AS (v int)");
    ok(&mut eng, "CREATE TABLE seen (v int)");
    ok(&mut eng, "CREATE TABLE src (k lookup_key)");
    ok(
        &mut eng,
        "CREATE FUNCTION see_new() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO seen VALUES ((NEW.k).v); RETURN NEW; END; $$",
    );
    ok(
        &mut eng,
        "CREATE TRIGGER t AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION see_new()",
    );
    ok(&mut eng, "INSERT INTO src VALUES (ROW(7)::lookup_key)");
    assert_eq!(rows(&mut eng, "SELECT * FROM seen"), [["7"]]);
}

#[test]
fn v272_reentry_cast_invoked_once_per_row() {
    // The cast a cross-type FK check invokes may itself INSERT
    // into the FK table (re-entry); PG invokes it once per checked
    // row, so the side-effect row appears exactly once per level.
    let mut eng = engine();
    ok(&mut eng, "CREATE TYPE fp_vch AS (v int)");
    ok(&mut eng, "CREATE TABLE cast_log (v int)");
    ok(
        &mut eng,
        "CREATE FUNCTION fp_vcast(x fp_vch) RETURNS int LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO cast_log VALUES ($1.v); \
         IF $1.v = 1 THEN INSERT INTO reentry_fk VALUES (row(2)::fp_vch); END IF; \
         RETURN $1.v; END; $$",
    );
    ok(
        &mut eng,
        "CREATE CAST (fp_vch AS int) WITH FUNCTION fp_vcast(fp_vch) AS IMPLICIT",
    );
    ok(&mut eng, "CREATE TABLE reentry_pk (a int primary key)");
    ok(&mut eng, "INSERT INTO reentry_pk VALUES (1), (2)");
    ok(
        &mut eng,
        "CREATE TABLE reentry_fk (a fp_vch, FOREIGN KEY (a) REFERENCES reentry_pk)",
    );
    ok(&mut eng, "INSERT INTO reentry_fk VALUES (row(1)::fp_vch)");
    assert_eq!(
        rows(&mut eng, "SELECT v FROM cast_log ORDER BY v"),
        [["1"], ["2"]]
    );
    assert_eq!(
        rows(
            &mut eng,
            "SELECT a, count(*) FROM reentry_fk GROUP BY a ORDER BY a"
        ),
        [["(1)", "1"], ["(2)", "1"]]
    );
}

#[test]
fn v272_composite_return_built_from_result_row() {
    // PG19 forms a composite-typed function result from the body
    // result row positionally; a one-column body returning a
    // one-field composite wraps the value rather than parsing it
    // as composite input text (rowtypes' price_key functions —
    // exposed once $1.id stopped reading NULL).
    let mut eng = engine();
    ok(&mut eng, "CREATE TYPE price_key AS (id integer)");
    ok(
        &mut eng,
        "CREATE FUNCTION key_of(x int) RETURNS price_key LANGUAGE SQL AS $$ SELECT $1 $$",
    );
    assert_eq!(rows(&mut eng, "SELECT key_of(10)"), [["(10)"]]);
    assert_eq!(rows(&mut eng, "SELECT (key_of(10)).id"), [["10"]]);
}

#[test]
fn v272_deferred_check_read_only_commit() {
    // fp_fk_ro: a deferred check at COMMIT locks the referenced
    // row FOR KEY SHARE — forbidden in a read-only transaction
    // unless the referenced table is temporary.
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE pk_ro (a int PRIMARY KEY)");
    ok(&mut eng, "INSERT INTO pk_ro VALUES (1)");
    ok(
        &mut eng,
        "CREATE TABLE fk_ro (a int REFERENCES pk_ro DEFERRABLE INITIALLY DEFERRED)",
    );
    ok(&mut eng, "INSERT INTO fk_ro VALUES (1)");
    let e = flush_x(&mut eng, true).expect_err("read-only flush should fail");
    assert_eq!(e.code, "25006");
    assert!(e.message.contains("FOR KEY SHARE"), "{}", e.message);

    let mut eng = engine();
    ok(&mut eng, "CREATE TEMP TABLE pk_ro (a int PRIMARY KEY)");
    ok(&mut eng, "INSERT INTO pk_ro VALUES (1)");
    ok(
        &mut eng,
        "CREATE TEMP TABLE fk_ro (a int REFERENCES pk_ro DEFERRABLE INITIALLY DEFERRED)",
    );
    ok(&mut eng, "INSERT INTO fk_ro VALUES (1)");
    flush_x(&mut eng, true).expect("temp parent exempt from the lock rule");
}
