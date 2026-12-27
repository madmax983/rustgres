/// v2.66: GROUPINGSETS — parenthesized grouping elements as real
/// multi-expression sets, GROUP BY ALL, output-alias resolution in
/// GROUP BY, and PG19 per-set NULL semantics for level grouping
/// expressions (select list, HAVING, SRF keys) in grouping-sets mode.
/// Ground truth: PG19 src/test/regress/sql/groupingsets.sql.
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

fn rows(eng: &mut Engine, sql: &str) -> Vec<Vec<String>> {
    match run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message)) {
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

fn setup(eng: &mut Engine) {
    run(eng, "create table gstest1 (a int, b int, v int)").unwrap();
    run(eng, "insert into gstest1 values (1,1,10),(1,2,20),(2,1,30)").unwrap();
}

#[test]
fn paren_grouping_sets_and_grouping_fn() {
    let mut eng = engine();
    setup(&mut eng);
    let got = rows(
        &mut eng,
        "select a, b, grouping(a,b), sum(v) from gstest1 \
         group by grouping sets ((a,b),(a),()) order by 1, 2, 3",
    );
    assert_eq!(
        got,
        vec![
            vec!["1", "1", "0", "10"],
            vec!["1", "2", "0", "20"],
            vec!["1", "NULL", "1", "30"],
            vec!["2", "1", "0", "30"],
            vec!["2", "NULL", "1", "30"],
            vec!["NULL", "NULL", "3", "60"],
        ]
    );
}

#[test]
fn rollup_paren_element_is_one_step() {
    let mut eng = engine();
    let got = rows(
        &mut eng,
        "select a, b, c from (values (1, 2, 3), (4, null, 6)) as t (a, b, c) \
         group by rollup((a, b), c) order by 1, 2, 3",
    );
    assert_eq!(got.len(), 5);
    assert_eq!(got[4], vec!["NULL", "NULL", "NULL"]);
}

#[test]
fn having_sees_null_for_absent_set_columns() {
    let mut eng = engine();
    setup(&mut eng);
    let got = rows(
        &mut eng,
        "select a, count(*) from gstest1 group by rollup(a) \
         having a is distinct from 1 order by 1",
    );
    assert_eq!(got, vec![vec!["2", "1"], vec!["NULL", "3"]]);
}

#[test]
fn composite_key_expr_null_in_other_set() {
    let mut eng = engine();
    let got = rows(
        &mut eng,
        "select (x+y)*1, sum(z) from (select 1 as x, 2 as y, 3 as z) s \
         group by grouping sets (x+y, x) order by 1",
    );
    assert_eq!(got, vec![vec!["3", "3"], vec!["NULL", "3"]]);
}

#[test]
fn group_by_all_and_alias_resolution() {
    let mut eng = engine();
    setup(&mut eng);
    let got = rows(
        &mut eng,
        "select a, b, count(*) from gstest1 group by all rollup(a,b) order by 1, 2",
    );
    assert_eq!(got.len(), 6);
    let got = rows(
        &mut eng,
        "select g as alias1, g as alias2 from generate_series(1,3) g \
         group by alias1, rollup(alias2) order by 1",
    );
    assert_eq!(got.len(), 6);
    // A column in NO grouping set still errors 42803.
    let err = run(
        &mut eng,
        "select a, v from gstest1 group by grouping sets ((a),(b))",
    )
    .unwrap_err();
    assert_eq!(err.code, "42803");
}

#[test]
fn pk_functional_dependency_in_grouping_sets() {
    let mut eng = engine();
    run(
        &mut eng,
        "create table gstest3 (a int, b int, c int, d int)",
    )
    .unwrap();
    run(&mut eng, "alter table gstest3 add primary key (a)").unwrap();
    run(&mut eng, "insert into gstest3 values (1,1,1,1),(2,2,2,2)").unwrap();
    let got = rows(
        &mut eng,
        "select a, d, grouping(a,b,c) from gstest3 \
         group by grouping sets ((a,b), (a,c)) order by 1, 3",
    );
    assert_eq!(
        got,
        vec![
            vec!["1", "1", "1"],
            vec!["1", "1", "2"],
            vec!["2", "2", "1"],
            vec!["2", "2", "2"],
        ]
    );
}

#[test]
fn grouping_call_inside_scalar_subquery_uses_outer_level() {
    let mut eng = engine();
    let got = rows(
        &mut eng,
        "select (select grouping(a)) from (values (1,2)) v1(a,b) \
         group by rollup(a) order by 1",
    );
    assert_eq!(got, vec![vec!["0"], vec!["1"]]);
    // Two levels up: the call associates with the level whose
    // grouping sets validate its arguments.
    let got = rows(
        &mut eng,
        "select(select (select grouping(e,f) from (values (1)) v2(c)) \
         from (values (1,2)) v1(a,b) group by (a,b)) \
         from (values(6,7)) v3(e,f) group by rollup(e,f) order by 1",
    );
    assert_eq!(got, vec![vec!["0"], vec!["1"], vec!["3"]]);
    // A GROUPING argument in no level's sets still errors 42803.
    let err = run(
        &mut eng,
        "select grouping(a,b) from (values (1,2)) v1(a,b) group by rollup(a)",
    )
    .unwrap_err();
    assert_eq!(err.code, "42803");
}

#[test]
fn srf_grouping_key_null_row_for_empty_set() {
    let mut eng = engine();
    let got = rows(
        &mut eng,
        "select generate_series(1, a) as g from (values (1, 1), (2, 2)) as t (a, b) \
         group by rollup(g) order by 1",
    );
    assert_eq!(got, vec![vec!["1"], vec!["2"], vec!["NULL"]]);
}
