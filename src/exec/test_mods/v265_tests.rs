/// v2.65: CREATE_VIEW RESIDUE — the ruleutils deparser
/// (pg_get_viewdef / pg_get_ruledef), view reloptions in pg_class,
/// views in pg_class/pg_views, restrict_nonsystem_relation_kind,
/// temp-view classification (temp deps, CREATE TEMP VIEW, temp
/// sequences), IS NORMALIZED / NORMALIZE, row-wise quantified
/// comparisons over VALUES, composite types over table rowtypes,
/// and the DROP CONSTRAINT functional-dependency dependency.
/// Ground truth: PG19 src/test/regress/sql/create_view.sql and
/// src/backend/utils/adt/ruleutils.c.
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

fn rows(eng: &mut Engine, sql: &str) -> Vec<Vec<Option<String>>> {
    match run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message)) {
        ExecResult::Select { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.to_text()).collect())
            .collect(),
        other => panic!("expected Select for {sql}, got {other:?}"),
    }
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

fn viewdef(eng: &mut Engine, name: &str) -> String {
    let r = rows(eng, &format!("SELECT pg_get_viewdef('{name}', true)"));
    r[0][0].clone().expect("viewdef should not be NULL")
}

#[test]
fn v265_viewdef_basic_and_join_using() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE t2 (a int, b int, c int)").unwrap();
    run(&mut eng, "CREATE TABLE t3 (ax int8, b int2, c numeric)").unwrap();
    run(
        &mut eng,
        "CREATE VIEW v1 AS SELECT * FROM t2 JOIN t3 USING (b, c)",
    )
    .unwrap();
    let d = viewdef(&mut eng, "v1");
    // PG's pg_get_viewdef output begins with a leading space.
    assert_eq!(
        d,
        " SELECT t2.b,\nt3.c,\nt2.a,\nt3.ax\nFROM t2\nJOIN t3 USING (b, c);"
    );
}

#[test]
fn v265_viewdef_star_and_literals() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE t (a int, b text)").unwrap();
    run(
        &mut eng,
        "CREATE VIEW v AS SELECT 'foo'::text = ANY (ARRAY['abc','def','foo']::text[]) AS c1 FROM t",
    )
    .unwrap();
    let d = viewdef(&mut eng, "v");
    // The array cast is absorbed into the element casts (PG
    // RelabelType on an ArrayExpr prints no outer cast).
    assert!(
        d.contains("'foo'::text = ANY (ARRAY['abc'::text, 'def'::text, 'foo'::text]) AS c1"),
        "{d}"
    );
}

#[test]
fn v265_reloptions_in_pg_class() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE t (a int)").unwrap();
    run(
        &mut eng,
        "CREATE VIEW sv WITH (security_invoker=false, security_barrier=true) AS SELECT * FROM t WHERE a > 0",
    )
    .unwrap();
    let r = rows(
        &mut eng,
        "SELECT reloptions FROM pg_class WHERE oid = 'sv'::regclass",
    );
    assert_eq!(
        r,
        vec![vec![s("{security_invoker=false,security_barrier=true}")]]
    );
    run(&mut eng, "ALTER VIEW sv SET (security_barrier=false)").unwrap();
    let r = rows(
        &mut eng,
        "SELECT reloptions FROM pg_class WHERE oid = 'sv'::regclass",
    );
    assert_eq!(
        r,
        vec![vec![s("{security_invoker=false,security_barrier=false}")]]
    );
    run(&mut eng, "ALTER VIEW sv RESET (security_barrier)").unwrap();
    let r = rows(
        &mut eng,
        "SELECT reloptions FROM pg_class WHERE oid = 'sv'::regclass",
    );
    assert_eq!(r, vec![vec![s("{security_invoker=false}")]]);
}

#[test]
fn v265_restrict_nonsystem_relation_kind() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE t (a int)").unwrap();
    run(&mut eng, "CREATE VIEW v AS SELECT * FROM t").unwrap();
    // The session layer installs the per-statement GUC snapshot
    // that check_view_access_restricted reads.
    let mut settings = std::collections::HashMap::new();
    settings.insert(
        "restrict_nonsystem_relation_kind".to_string(),
        "view".to_string(),
    );
    crate::exec::rls::set_current_settings(settings);
    let e = run(&mut eng, "SELECT * FROM v").unwrap_err();
    assert_eq!(e.code, "55000");
    let e = run(&mut eng, "INSERT INTO v VALUES (1)").unwrap_err();
    assert_eq!(e.code, "55000");
    crate::exec::rls::set_current_settings(std::collections::HashMap::new());
    assert_eq!(rows(&mut eng, "SELECT * FROM v").len(), 0);
}

#[test]
fn v265_temp_view_classification() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE bt (a int)").unwrap();
    run(&mut eng, "CREATE TEMP TABLE tt (a int)").unwrap();
    run(&mut eng, "CREATE VIEW v_dep AS SELECT * FROM tt").unwrap();
    run(&mut eng, "CREATE TEMP VIEW v_expl AS SELECT * FROM bt").unwrap();
    run(&mut eng, "CREATE VIEW v_chain AS SELECT * FROM v_dep").unwrap();
    run(&mut eng, "CREATE TEMP SEQUENCE seq_t").unwrap();
    run(
        &mut eng,
        "CREATE VIEW v_seq AS SELECT nextval('seq_t') AS n",
    )
    .unwrap();
    run(&mut eng, "CREATE VIEW v_plain AS SELECT * FROM bt").unwrap();
    let temp_of = |eng: &mut Engine, name: &str| -> String {
        let r = rows(
            eng,
            &format!(
                "SELECT nspname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relname = '{name}'"
            ),
        );
        r[0][0].clone().unwrap()
    };
    assert_eq!(temp_of(&mut eng, "v_dep"), "pg_temp");
    assert_eq!(temp_of(&mut eng, "v_expl"), "pg_temp");
    assert_eq!(temp_of(&mut eng, "v_chain"), "pg_temp");
    assert_eq!(temp_of(&mut eng, "v_seq"), "pg_temp");
    assert_eq!(temp_of(&mut eng, "v_plain"), "public");
}

#[test]
fn v265_is_normalized_and_normalize() {
    let mut eng = engine();
    let r = rows(
        &mut eng,
        "SELECT 'foo' IS NORMALIZED, 'foo' IS NFKC NORMALIZED, normalize('bar')",
    );
    assert_eq!(r, vec![vec![s("t"), s("t"), s("bar")]]);
    run(
        &mut eng,
        "CREATE VIEW nv AS SELECT 'foo' IS NFKC NORMALIZED AS isn FROM (SELECT 1) q",
    )
    .unwrap();
    let d = viewdef(&mut eng, "nv");
    assert!(d.contains("('foo'::text IS NFKC NORMALIZED) AS isn"), "{d}");
}

#[test]
fn v265_row_quantified_over_values() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE v (x int, y int)").unwrap();
    run(&mut eng, "INSERT INTO v VALUES (1, 2), (3, 4)").unwrap();
    let r = rows(
        &mut eng,
        "SELECT (x, y) <= ANY (VALUES (1,2),(3,4)), (x, y) <> ALL (VALUES (1,2),(3,4)) FROM v ORDER BY x",
    );
    assert_eq!(r, vec![vec![s("t"), s("f")], vec![s("t"), s("f")],]);
    run(
        &mut eng,
        "CREATE VIEW qv AS SELECT (x, y) <> ALL (VALUES (1,2),(3,4)) AS c FROM v",
    )
    .unwrap();
    let d = viewdef(&mut eng, "qv");
    assert!(
        d.contains("((x, y) <> ALL ( VALUES (1,2), (3,4))) AS c"),
        "{d}"
    );
}

#[test]
fn v265_composite_over_rowtype_and_unknown_cast() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE t (a int, b text)").unwrap();
    run(&mut eng, "CREATE TYPE tc AS (f t)").unwrap();
    let r = rows(&mut eng, "SELECT 'foo'::unknown, pg_typeof('foo'::unknown)");
    assert_eq!(r, vec![vec![s("foo"), s("text")]]);
}

#[test]
fn v265_drop_constraint_fd_dependency() {
    let mut eng = engine();
    run(
        &mut eng,
        "CREATE TABLE base (key int PRIMARY KEY, data varchar(20))",
    )
    .unwrap();
    run(
        &mut eng,
        "CREATE VIEW kv AS SELECT * FROM base GROUP BY key",
    )
    .unwrap();
    let e = run(&mut eng, "ALTER TABLE base DROP CONSTRAINT base_pkey").unwrap_err();
    assert_eq!(e.code, "2BP01");
    run(&mut eng, "DROP VIEW kv").unwrap();
    run(&mut eng, "ALTER TABLE base DROP CONSTRAINT base_pkey").unwrap();
}

#[test]
fn v265_recursive_view_creation_does_not_crash() {
    // lock.sql's lock_view2 <-> lock_view3 pair: CREATE OR REPLACE
    // makes the two views mutually recursive. PG stores such views
    // (the recursion errors only on expansion); the eref snapshot
    // capture must not recurse forever describing through the cycle.
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE lt1 (a int)").unwrap();
    run(&mut eng, "CREATE TABLE lt1a (a int)").unwrap();
    run(&mut eng, "CREATE VIEW lv2(a, b) AS SELECT * FROM lt1, lt1a").unwrap();
    run(&mut eng, "CREATE VIEW lv3 AS SELECT * FROM lv2").unwrap();
    run(&mut eng, "CREATE OR REPLACE VIEW lv2 AS SELECT * FROM lv3").unwrap();
    run(&mut eng, "CREATE VIEW lv7 AS SELECT * FROM lv2").unwrap();
    run(&mut eng, "DROP VIEW lv7").unwrap();
}

#[test]
fn v265_from_coalesce_col_defs_match() {
    // PG19 execSRF.c tupledesc_match: a FROM special form with a
    // column definition list must produce a row of that shape.
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE t (x int)").unwrap();
    run(&mut eng, "INSERT INTO t VALUES (1)").unwrap();
    let e = run(
        &mut eng,
        "SELECT * FROM t, coalesce(row(1)) AS (a int, b int)",
    )
    .unwrap_err();
    assert_eq!(e.code, "42804");
    let r = rows(
        &mut eng,
        "SELECT a, b FROM t, coalesce(row(1, 2)) AS (a int, b int)",
    );
    assert_eq!(r, vec![vec![s("1"), s("2")]]);
}

#[test]
fn v265_pg_views_and_viewdef_fallback() {
    let mut eng = engine();
    run(&mut eng, "CREATE TABLE t (a int)").unwrap();
    run(&mut eng, "CREATE VIEW v AS SELECT a FROM t WHERE a > 1").unwrap();
    let r = rows(
        &mut eng,
        "SELECT schemaname, viewname, definition FROM pg_views WHERE viewname = 'v'",
    );
    assert_eq!(r.len(), 1);
    assert_eq!(r[0][0], s("public"));
    assert_eq!(r[0][1], s("v"));
    assert!(
        r[0][2]
            .clone()
            .unwrap()
            .contains("SELECT a FROM t WHERE a > 1;")
    );
}
