/// v2.63: ROWSECURITY RESIDUE — tid operators and the 1-based
/// ctid, aggregate-context engine functions (set_config /
/// current_setting / current_user inside grouped queries),
/// set_config's canonical boolean return, policy-qual deparse of
/// subqueries (pg_policies / pg_get_expr), view-owner RLS context
/// (policies evaluated as the view owner, subqueries inheriting the
/// expansion's checkAsUser), the new row's (InvalidBlockNumber, 0)
/// ctid inside WITH CHECK, ANALYZE statistics keyed by the resolved
/// schema-qualified table name, pg_stats' privilege/RLS visibility
/// filter, EXPLAIN privilege parity for view DML (chain check on
/// the view + suppressed base validation), EXPLAIN of a short
/// INSERT..SELECT source (PG pads with defaults), and the
/// analysis-time privilege check on policy-subquery tables.
/// Ground truth: PG19 src/test/regress/sql/rowsecurity.sql,
/// src/backend/utils/adt/tid.c, src/backend/rewrite/rowsecurity.c,
/// src/backend/commands/analyze.c, src/backend/catalog/system_views.sql
/// (pg_stats), src/backend/parser/analyze.c.
use super::*;
use crate::sql::parse_statement;

fn engine() -> Engine {
    Engine::new()
}

fn run_as(eng: &mut Engine, sql: &str, role: &str) -> Result<ExecResult, ExecError> {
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
        role,
        read_only: false,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    execute(eng, &mut ctx, &stmt)
}

fn run(eng: &mut Engine, sql: &str) -> Result<ExecResult, ExecError> {
    run_as(eng, sql, "postgres")
}

fn rows_as(eng: &mut Engine, sql: &str, role: &str) -> Vec<Vec<Option<String>>> {
    match run_as(eng, sql, role)
        .unwrap_or_else(|e| panic!("{sql} as {role} -> {} {}", e.code, e.message))
    {
        ExecResult::Select { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.to_text()).collect())
            .collect(),
        other => panic!("expected Select for {sql}, got {other:?}"),
    }
}

fn rows(eng: &mut Engine, sql: &str) -> Vec<Vec<Option<String>>> {
    rows_as(eng, sql, "postgres")
}

fn err_as(eng: &mut Engine, sql: &str, role: &str) -> ExecError {
    match run_as(eng, sql, role) {
        Err(e) => e,
        Ok(r) => panic!("expected error for {sql} as {role}, got {r:?}"),
    }
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

#[test]
fn v263_tid_operators_and_one_based_ctid() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE tt (a int)").unwrap();
    run(&mut eng, "INSERT INTO tt VALUES (10), (20), (30)").unwrap();
    // PG19 itemptr.h: the first heap tuple is (0,1), not (0,0).
    let out = rows(&mut eng, "SELECT ctid FROM tt");
    assert_eq!(
        out,
        vec![vec![s("(0,1)")], vec![s("(0,2)")], vec![s("(0,3)")]]
    );
    // text -> tid coercion in comparisons.
    let out = rows(&mut eng, "SELECT a FROM tt WHERE ctid = '(0,2)'");
    assert_eq!(out, vec![vec![s("20")]]);
    let out = rows(&mut eng, "SELECT a FROM tt WHERE ctid > '(0,1)' ORDER BY a");
    assert_eq!(out, vec![vec![s("20")], vec![s("30")]]);
    let out = rows(&mut eng, "SELECT a FROM tt WHERE '(0,3)'::tid = ctid");
    assert_eq!(out, vec![vec![s("30")]]);
    // An UPDATE's new version lands at the next position.
    run(&mut eng, "UPDATE tt SET a = 99 WHERE a = 10").unwrap();
    let out = rows(&mut eng, "SELECT ctid FROM tt WHERE a = 99");
    assert_eq!(out, vec![vec![s("(0,4)")]]);
}

#[test]
fn v263_set_config_canonical_bool() {
    let mut eng = engine();
    // PG19 guc: a boolean GUC's set_config returns the canonical
    // 'on'/'off' spelling, not the input text.
    let out = rows(&mut eng, "SELECT set_config('row_security', 'false', true)");
    assert_eq!(out, vec![vec![s("off")]]);
    let out = rows(&mut eng, "SELECT set_config('row_security', 'on', true)");
    assert_eq!(out, vec![vec![s("on")]]);
    let out = rows(&mut eng, "SELECT set_config('work_mem', '4MB', true)");
    assert_eq!(out, vec![vec![s("4MB")]]);
}

#[test]
fn v263_grouped_engine_functions() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE gt (a int)").unwrap();
    run(&mut eng, "INSERT INTO gt VALUES (1), (2)").unwrap();
    // A non-aggregate engine function beside an aggregate evaluates
    // once over the grouped level (PG19: it is not an aggregate, so
    // it rides the same target list).
    let out = rows(
        &mut eng,
        "SELECT current_setting('row_security') || string_agg(a::text, ',') FROM gt",
    );
    assert_eq!(out, vec![vec![s("on1,2")]]);
    let out = rows(
        &mut eng,
        "SELECT set_config('row_security', 'off', true) || string_agg(a::text, ',') FROM gt",
    );
    assert_eq!(out, vec![vec![s("off1,2")]]);
    let out = rows(&mut eng, "SELECT current_user || max(a)::text FROM gt");
    assert_eq!(out, vec![vec![s("postgres2")]]);
}

#[test]
fn v263_policy_deparse_subquery() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE zt (a int, b text)").unwrap();
    run(&mut eng, "CREATE TABLE bl (b text)").unwrap();
    run(
        &mut eng,
        "CREATE POLICY zp ON zt USING (b NOT IN (SELECT b FROM bl))",
    )
    .unwrap();
    let out = rows(
        &mut eng,
        "SELECT qual FROM pg_policies WHERE tablename = 'zt'",
    );
    assert_eq!(out.len(), 1);
    let qual = out[0][0].clone().unwrap();
    assert!(
        qual.contains("NOT IN (SELECT") && qual.contains("bl.b"),
        "qual deparse must be SQL, got: {qual}"
    );
    assert!(
        !qual.contains("ScalarSub") && !qual.contains("Expr::"),
        "qual must not be an AST debug dump: {qual}"
    );
}

#[test]
fn v263_view_owner_rls_context() {
    // Mirrors the suite's "View and Table owners are different"
    // case: bob owns the view over alice's table; alice (the table
    // owner) querying through bob's view gets BOB's policy rows,
    // not her owner bypass.
    let mut eng = engine();
    run(&mut eng, "CREATE USER alice LOGIN").unwrap();
    run(&mut eng, "CREATE USER bob LOGIN").unwrap();
    run(&mut eng, "CREATE ROLE g1 NOLOGIN").unwrap();
    run(&mut eng, "GRANT g1 TO bob").unwrap();
    run_as(&mut eng, "CREATE TABLE zt (a int)", "alice").unwrap();
    run_as(
        &mut eng,
        "INSERT INTO zt VALUES (1), (2), (3), (4)",
        "alice",
    )
    .unwrap();
    run_as(
        &mut eng,
        "CREATE POLICY zp ON zt FOR SELECT TO g1 USING (a % 2 = 0)",
        "alice",
    )
    .unwrap();
    run_as(
        &mut eng,
        "ALTER TABLE zt ENABLE ROW LEVEL SECURITY",
        "alice",
    )
    .unwrap();
    run_as(&mut eng, "GRANT SELECT ON zt TO bob", "alice").unwrap();
    run_as(&mut eng, "CREATE VIEW zv AS SELECT a FROM zt", "bob").unwrap();
    run_as(&mut eng, "GRANT SELECT ON zv TO alice", "bob").unwrap();
    // Direct as the owner: bypass, all rows.
    let out = rows_as(&mut eng, "SELECT a FROM zt ORDER BY a", "alice");
    assert_eq!(out.len(), 4, "owner bypass on direct read: {out:?}");
    // Direct as bob: g1's policy only.
    let out = rows_as(&mut eng, "SELECT a FROM zt ORDER BY a", "bob");
    assert_eq!(out, vec![vec![s("2")], vec![s("4")]]);
    // Through bob's view as alice: policies evaluated as the view
    // owner (bob) — the even rows, NOT alice's bypass.
    let out = rows_as(&mut eng, "SELECT a FROM zv ORDER BY a", "alice");
    assert_eq!(out, vec![vec![s("2")], vec![s("4")]]);
}

#[test]
fn v263_new_row_ctid_in_with_check() {
    let mut eng = engine();
    run(&mut eng, "CREATE USER alice LOGIN").unwrap();
    run(&mut eng, "CREATE USER bob LOGIN").unwrap();
    run_as(&mut eng, "CREATE TABLE ct (a int, b text)", "alice").unwrap();
    // PG19: a candidate tuple's ctid during WITH CHECK is the
    // invalid item pointer (4294967295,0) — a policy keyed on it
    // admits the row; one keyed on a real position rejects it.
    run_as(
        &mut eng,
        "CREATE POLICY cp ON ct FOR INSERT WITH CHECK (ctid = '(4294967295,0)')",
        "alice",
    )
    .unwrap();
    run_as(
        &mut eng,
        "ALTER TABLE ct ENABLE ROW LEVEL SECURITY",
        "alice",
    )
    .unwrap();
    run_as(&mut eng, "GRANT INSERT ON ct TO bob", "alice").unwrap();
    run_as(&mut eng, "INSERT INTO ct VALUES (1, 'x')", "bob").unwrap();
    run_as(&mut eng, "CREATE TABLE ct2 (a int)", "alice").unwrap();
    run_as(
        &mut eng,
        "CREATE POLICY cp2 ON ct2 FOR INSERT WITH CHECK (ctid = '(0,1)')",
        "alice",
    )
    .unwrap();
    run_as(
        &mut eng,
        "ALTER TABLE ct2 ENABLE ROW LEVEL SECURITY",
        "alice",
    )
    .unwrap();
    run_as(&mut eng, "GRANT INSERT ON ct2 TO bob", "alice").unwrap();
    let e = err_as(&mut eng, "INSERT INTO ct2 VALUES (1)", "bob");
    assert_eq!(e.code, "42501", "got {} {}", e.code, e.message);
}

#[test]
fn v263_analyze_schema_qualified_and_pg_stats_visibility() {
    let mut eng = engine();
    run(&mut eng, "CREATE USER alice LOGIN").unwrap();
    run(&mut eng, "CREATE USER bob LOGIN").unwrap();
    run(&mut eng, "CREATE SCHEMA s1").unwrap();
    run_as(&mut eng, "CREATE TABLE s1.t1 (a int, b text)", "alice").unwrap();
    run_as(
        &mut eng,
        "INSERT INTO s1.t1 VALUES (1,'x'),(2,'y'),(3,'x')",
        "alice",
    )
    .unwrap();
    // ANALYZE as written must key the statistics by the resolved
    // schema-qualified name, or pg_stats shows nothing.
    run_as(&mut eng, "ANALYZE s1.t1", "alice").unwrap();
    let out = rows_as(
        &mut eng,
        "SELECT attname FROM pg_stats WHERE schemaname = 's1' AND tablename = 't1' ORDER BY attname",
        "alice",
    );
    assert_eq!(out, vec![vec![s("a")], vec![s("b")]]);
    // PG19 pg_stats: statistics are hidden from a role while row
    // security is active for it on that table.
    run_as(
        &mut eng,
        "ALTER TABLE s1.t1 ENABLE ROW LEVEL SECURITY",
        "alice",
    )
    .unwrap();
    run_as(&mut eng, "GRANT SELECT ON s1.t1 TO bob", "alice").unwrap();
    let out = rows_as(
        &mut eng,
        "SELECT attname FROM pg_stats WHERE schemaname = 's1' AND tablename = 't1'",
        "bob",
    );
    assert!(
        out.is_empty(),
        "bob must not see stats under active RLS: {out:?}"
    );
    let out = rows_as(
        &mut eng,
        "SELECT attname FROM pg_stats WHERE schemaname = 's1' AND tablename = 't1'",
        "alice",
    );
    assert_eq!(out.len(), 2, "owner still sees the stats: {out:?}");
}

#[test]
fn v263_explain_view_dml_privilege_parity() {
    let mut eng = engine();
    run(&mut eng, "CREATE USER alice LOGIN").unwrap();
    run(&mut eng, "CREATE USER carol LOGIN").unwrap();
    run_as(&mut eng, "CREATE TABLE b1 (a int, b text)", "alice").unwrap();
    run_as(&mut eng, "INSERT INTO b1 VALUES (4, 'xxx')", "alice").unwrap();
    run_as(
        &mut eng,
        "CREATE VIEW bv1 WITH (security_barrier) AS SELECT a, b FROM b1",
        "alice",
    )
    .unwrap();
    run_as(&mut eng, "GRANT ALL ON bv1 TO carol", "alice").unwrap();
    // Carol holds the view grant only: EXPLAIN of view DML validates
    // like execution (chain check on the view), not as a fresh
    // privilege check on the base table.
    match run_as(
        &mut eng,
        "EXPLAIN (COSTS OFF) UPDATE bv1 SET b = 'yyy' WHERE a = 4",
        "carol",
    )
    .unwrap()
    {
        ExecResult::Explain { .. } => {}
        other => panic!("expected Explain, got {other:?}"),
    }
    match run_as(
        &mut eng,
        "EXPLAIN (COSTS OFF) DELETE FROM bv1 WHERE a = 4",
        "carol",
    )
    .unwrap()
    {
        ExecResult::Explain { .. } => {}
        other => panic!("expected Explain, got {other:?}"),
    }
    // The same statement against the base table itself still 42501s.
    let e = err_as(
        &mut eng,
        "EXPLAIN (COSTS OFF) UPDATE b1 SET b = 'yyy' WHERE a = 4",
        "carol",
    );
    assert_eq!(e.code, "42501");
    // And plain execution through the view works for carol.
    run_as(&mut eng, "UPDATE bv1 SET b = 'yyy' WHERE a = 4", "carol").unwrap();
}

#[test]
fn v263_explain_insert_select_short_source() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE it (a int, b int, c int)").unwrap();
    // PG19 pads a short INSERT..SELECT source with defaults (the
    // plan's Output shows the NULL pad); only the VALUES form
    // requires exact arity.
    match run(
        &mut eng,
        "EXPLAIN (COSTS OFF) INSERT INTO it SELECT b, c FROM it",
    )
    .unwrap()
    {
        ExecResult::Explain { .. } => {}
        other => panic!("expected Explain, got {other:?}"),
    }
    run(&mut eng, "INSERT INTO it SELECT b, c FROM it").unwrap();
    // Same rule for VALUES: no list -> pad; explicit list -> 42601.
    match run(&mut eng, "EXPLAIN (COSTS OFF) INSERT INTO it VALUES (1)").unwrap() {
        ExecResult::Explain { .. } => {}
        other => panic!("expected Explain, got {other:?}"),
    }
    run(&mut eng, "INSERT INTO it VALUES (7)").unwrap();
    let out = rows(&mut eng, "SELECT a, b, c FROM it WHERE a = 7");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0][1], None, "padded column takes its default/NULL");
    let e = err(
        &mut eng,
        "EXPLAIN (COSTS OFF) INSERT INTO it (a, b, c) VALUES (1)",
    );
    assert_eq!(e.code, "42601");
    let e = err(
        &mut eng,
        "EXPLAIN (COSTS OFF) INSERT INTO it (a, b, c) SELECT b FROM it",
    );
    assert_eq!(e.code, "42601");
}

fn err(eng: &mut Engine, sql: &str) -> ExecError {
    err_as(eng, sql, "postgres")
}

#[test]
fn v263_explain_policy_subquery_privilege_check() {
    let mut eng = engine();
    run(&mut eng, "CREATE USER alice LOGIN").unwrap();
    run(&mut eng, "CREATE USER bob LOGIN").unwrap();
    run_as(&mut eng, "CREATE TABLE z1 (a int, b text)", "alice").unwrap();
    run_as(&mut eng, "INSERT INTO z1 VALUES (1, 'x')", "alice").unwrap();
    run_as(&mut eng, "CREATE TABLE z1_blacklist (b text)", "alice").unwrap();
    run_as(
        &mut eng,
        "CREATE POLICY p3 ON z1 USING (b NOT IN (SELECT b FROM z1_blacklist))",
        "alice",
    )
    .unwrap();
    run_as(
        &mut eng,
        "ALTER TABLE z1 ENABLE ROW LEVEL SECURITY",
        "alice",
    )
    .unwrap();
    run_as(&mut eng, "GRANT SELECT ON z1 TO bob", "alice").unwrap();
    // Bob owns the view (as in the suite's blacklist segment), so
    // z1 is scanned as bob and its policy's blacklist subquery is
    // checked as bob.
    run_as(
        &mut eng,
        "CREATE VIEW rls_view AS SELECT a, b FROM z1",
        "bob",
    )
    .unwrap();
    // Bob (view owner alice's grantee, but no blacklist access):
    // the policy expands during analysis, so even EXPLAIN 42501s —
    // as does the plain SELECT.
    let e = err_as(
        &mut eng,
        "EXPLAIN (COSTS OFF) SELECT * FROM rls_view",
        "bob",
    );
    assert_eq!(e.code, "42501", "got {} {}", e.code, e.message);
    let e = err_as(&mut eng, "SELECT * FROM rls_view", "bob");
    assert_eq!(e.code, "42501", "got {} {}", e.code, e.message);
    // Grant the blacklist read and both go through.
    run_as(&mut eng, "GRANT SELECT ON z1_blacklist TO bob", "alice").unwrap();
    match run_as(
        &mut eng,
        "EXPLAIN (COSTS OFF) SELECT * FROM rls_view",
        "bob",
    )
    .unwrap()
    {
        ExecResult::Explain { .. } => {}
        other => panic!("expected Explain, got {other:?}"),
    }
}
