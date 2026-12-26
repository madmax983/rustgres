/// v2.64: SUBSELECT RESIDUE — LIMIT ALL / LIMIT NULL / OFFSET NULL
/// (PG19 gram.y limit clause), VALUES subqueries carrying their own
/// ORDER BY / LIMIT / OFFSET in IN and FROM positions (select_with_parens),
/// redundant parens around an IN subquery (`IN ((VALUES ...))`),
/// correlated references to enclosing levels inside aggregate subqueries
/// (qualified, unqualified, and whole-row forms), and CTE bodies inside
/// LATERAL / correlated subqueries seeing the enclosing scopes (the
/// executor's materialize path and the Describe path's describe_cte).
/// Ground truth: PG19 src/test/regress/sql/subselect.sql, gram.y
/// (limit clause, select_with_parens), nodeFuncs / parse analysis for
/// outer-level Vars in aggregate subqueries.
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

fn setup(eng: &mut Engine) {
    run(eng, "CREATE TABLE int4_tbl (f1 int)").unwrap();
    run(eng, "INSERT INTO int4_tbl VALUES (0),(123456),(-123456)").unwrap();
    run(eng, "CREATE TABLE onek (unique1 int, four int, ten int)").unwrap();
    run(eng, "INSERT INTO onek VALUES (1,1,1),(2,2,2),(3,3,3)").unwrap();
}

#[test]
fn v264_limit_all_null_and_offset_null() {
    let mut eng = engine();
    setup(&mut eng);
    assert_eq!(rows(&mut eng, "SELECT f1 FROM int4_tbl LIMIT ALL").len(), 3);
    assert_eq!(
        rows(&mut eng, "SELECT f1 FROM int4_tbl LIMIT NULL").len(),
        3
    );
    assert_eq!(
        rows(&mut eng, "SELECT f1 FROM int4_tbl OFFSET NULL").len(),
        3
    );
    // LIMIT NULL still honors a following OFFSET.
    let out = rows(&mut eng, "SELECT f1 FROM int4_tbl LIMIT NULL OFFSET 2");
    assert_eq!(out, vec![vec![s("-123456")]]);
    // The subquery form from subselect.sql.
    let out = rows(
        &mut eng,
        "SELECT f1 FROM int4_tbl o WHERE EXISTS \
         (SELECT 1 FROM int4_tbl i WHERE i.f1 = o.f1 LIMIT NULL)",
    );
    assert_eq!(out.len(), 3);
}

#[test]
fn v264_values_subquery_with_tail() {
    let mut eng = engine();
    setup(&mut eng);
    // ORDER BY / LIMIT / OFFSET on a VALUES IN-subquery.
    let out = rows(
        &mut eng,
        "SELECT ten FROM onek WHERE unique1 IN (VALUES (1), (2) ORDER BY 1)",
    );
    assert_eq!(out, vec![vec![s("1")], vec![s("2")]]);
    let out = rows(
        &mut eng,
        "SELECT ten FROM onek WHERE unique1 IN (VALUES (1), (2) LIMIT 1)",
    );
    assert_eq!(out, vec![vec![s("1")]]);
    let out = rows(
        &mut eng,
        "SELECT ten FROM onek WHERE unique1 IN (VALUES (1), (2) OFFSET 1)",
    );
    assert_eq!(out, vec![vec![s("2")]]);
    // Same clauses on a FROM-position VALUES derived table.
    let out = rows(
        &mut eng,
        "SELECT * FROM (VALUES (2),(1) ORDER BY 1 LIMIT 1) v(x)",
    );
    assert_eq!(out, vec![vec![s("1")]]);
}

#[test]
fn v264_parenthesized_values_in() {
    let mut eng = engine();
    setup(&mut eng);
    // `IN ((VALUES ...))` is a parenthesized subquery, not a function call.
    let out = rows(
        &mut eng,
        "SELECT ten FROM onek t WHERE 1.0::integer IN ((VALUES (1), (3)))",
    );
    assert_eq!(out.len(), 3);
    let out = rows(
        &mut eng,
        "SELECT ten FROM onek t WHERE unique1 IN ((VALUES (1), (3)))",
    );
    assert_eq!(out, vec![vec![s("1")], vec![s("3")]]);
}

#[test]
fn v264_outer_refs_in_aggregate_subquery() {
    let mut eng = engine();
    setup(&mut eng);
    // Qualified outer ref beside an aggregate (was 42703).
    let out = rows(
        &mut eng,
        "SELECT (SELECT (j.x)::int + count(*) FROM int4_tbl) FROM (SELECT 1 AS x) j",
    );
    assert_eq!(out, vec![vec![s("4")]]);
    // Whole-row outer ref beside an aggregate (the subselect.sql shape).
    let out = rows(
        &mut eng,
        "SELECT 1 FROM ((SELECT (SELECT 1) AS x) ss1 CROSS JOIN int4_tbl i4) j \
         WHERE (1, 1) IN (SELECT (j IS NULL)::int, count(*) FROM int4_tbl)",
    );
    assert!(out.is_empty());
    // Plain-table outer ref in a row-wise IN aggregate subquery.
    let out = rows(
        &mut eng,
        "SELECT f1 FROM int4_tbl t \
         WHERE (1, 1) IN (SELECT (t.f1)::int, count(*) FROM int4_tbl)",
    );
    assert!(out.is_empty());
}

#[test]
fn v264_lateral_with_outer_refs() {
    let mut eng = engine();
    setup(&mut eng);
    // Plain WITH inside LATERAL referencing the left row.
    let out = rows(
        &mut eng,
        "SELECT ss.a FROM onek o CROSS JOIN LATERAL \
         (WITH x(a) AS (SELECT o.four) SELECT * FROM x) ss ORDER BY 1",
    );
    assert_eq!(out, vec![vec![s("1")], vec![s("2")], vec![s("3")]]);
    // WITH RECURSIVE inside LATERAL, seed referencing the left row:
    // per onek row, x = four..four+1, so sum(ss.a) = 1+2 + 2+3 + 3+4.
    let out = rows(
        &mut eng,
        "SELECT sum(ss.a) FROM onek o CROSS JOIN LATERAL \
         (WITH RECURSIVE x(a) AS (SELECT o.four AS a \
          UNION ALL SELECT a + 1 FROM x WHERE a < o.four + 1) \
          SELECT * FROM x) ss",
    );
    assert_eq!(out, vec![vec![s("15")]]);
    // Uncorrelated WITH inside LATERAL still works.
    let out = rows(
        &mut eng,
        "SELECT count(*) FROM onek o CROSS JOIN LATERAL \
         (WITH x(a) AS (SELECT 7) SELECT * FROM x) ss",
    );
    assert_eq!(out, vec![vec![s("3")]]);
}
