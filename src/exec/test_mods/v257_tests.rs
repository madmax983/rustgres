/// v2.57: POLYMORPHISM — PG19 polymorphic function binding:
/// parameter defaults (stored, WAL-round-tripped, filled at call
/// time with PG19 candidate counting), named notation in scalar
/// and FROM calls, VARIADIC marker semantics (zero-element
/// no-default mismatch, explicitly-supplied empty typed arrays),
/// unknown-literal coercion to the bound array type, polymorphic
/// aggregates with NULL initial state, and static pg_typeof of a
/// polymorphic call. Ground truth: PG19 polymorphism regression
/// suite. Scope: hidden_files/v257/scope.md.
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

#[test]
fn v257_defaults_fill_and_candidate_counting() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create function dfunc(int = 1, int = 2) returns int as $$ select 2 $$ language sql",
    );
    ok(
        &mut eng,
        "create function dfunc(int = 1, int = 2, int = 3, int = 4) returns int as $$ select 4 $$ language sql",
    );
    // PG19: with 0-2 supplied arguments the two candidates are
    // equally exact after default expansion -> not unique (42883).
    assert_eq!(err_code(&mut eng, "select dfunc()"), "42883");
    assert_eq!(err_code(&mut eng, "select dfunc(1)"), "42883");
    assert_eq!(err_code(&mut eng, "select dfunc(1, 2)"), "42883");
    // Three supplied arguments fit only the 4-parameter candidate.
    assert_eq!(one(&mut eng, "select dfunc(1, 2, 3)"), "4");
}

#[test]
fn v257_variadic_zero_elements_needs_default() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create function dfunc(a variadic int[]) returns int as $$ select array_upper($1, 1) $$ language sql",
    );
    // PG19: a VARIADIC parameter without a default cannot be
    // omitted entirely.
    assert_eq!(err_code(&mut eng, "select dfunc()"), "42883");
    assert_eq!(one(&mut eng, "select dfunc(10, 20)"), "2");
    ok(
        &mut eng,
        "create or replace function dfunc(a variadic int[] default array[]::int[]) returns int as $$ select array_upper($1, 1) $$ language sql",
    );
    assert_eq!(one(&mut eng, "select dfunc()"), "NULL");
}

#[test]
fn v257_empty_typed_variadic_array_determines_element() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create function myleast(variadic anyarray) returns anyelement as $$ select min($1[i]) from generate_subscripts($1, 1) g(i) $$ language sql immutable strict",
    );
    // The empty array's declared element type determines the
    // polymorphic binding statically (no 42P13); the result is
    // NULL because the strict body sees an empty array's min.
    assert_eq!(
        one(&mut eng, "select myleast(variadic array[]::int[])"),
        "NULL"
    );
    assert_eq!(one(&mut eng, "select myleast(10, 1, 20, 33)"), "1");
    // pg_typeof resolves the polymorphic return statically.
    assert_eq!(
        one(&mut eng, "select pg_typeof(myleast(10, 1, 20, 33))"),
        "integer"
    );
}

#[test]
fn v257_polymorphic_aggregate_null_state() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create function first_el_transfn(anyarray, anyelement) returns anyarray as 'select $1 || $2' language sql immutable",
    );
    ok(
        &mut eng,
        "create function first_el(anyarray) returns anyelement as 'select $1[1]' language sql strict immutable",
    );
    ok(
        &mut eng,
        "create aggregate first_el_agg_any(anyelement) (SFUNC = first_el_transfn, STYPE = anyarray, FINALFUNC = first_el)",
    );
    // The NULL initial state behaves as an empty array through the
    // body's array_append-shaped `||` (PG19 fetch_array_arg_replace_nulls).
    assert_eq!(
        one(
            &mut eng,
            "select first_el_agg_any(x) from generate_series(1, 10) x"
        ),
        "1"
    );
    assert_eq!(
        one(&mut eng, "select first_el_transfn(null::int[], 7)"),
        "{7}"
    );
}

#[test]
fn v257_from_variadic_and_literal_coercion() {
    let mut eng = engine();
    ok(
        &mut eng,
        "create function anyctest(variadic anycompatiblearray) returns anycompatiblearray as $$ select $1 $$ language sql",
    );
    // VARIADIC marker in FROM resolves the variadic overload and
    // the output column carries the bound array type.
    assert_eq!(
        col(
            &mut eng,
            "select x, pg_typeof(x) from anyctest(variadic array[11, 12]) x",
            1
        ),
        vec!["integer[]".to_string()]
    );
    assert_eq!(
        col(
            &mut eng,
            "select x, pg_typeof(x) from anyctest(variadic array[11, 12.2]) x",
            1
        ),
        vec!["numeric[]".to_string()]
    );
    ok(
        &mut eng,
        "drop function anyctest(variadic anycompatiblearray)",
    );
    ok(
        &mut eng,
        "create function anyctest(a anycompatible, b anycompatiblearray) returns anycompatiblearray as $$ select array[$1] || $2 $$ language sql",
    );
    // An unknown literal bound to anycompatiblearray parses as an
    // array literal of the determined element type (numeric).
    assert_eq!(
        one(&mut eng, "select x from anyctest(12.3, '{13,14.4}') x"),
        "{12.3,13,14.4}"
    );
}
