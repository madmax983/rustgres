/// v2.51: WINDOW REMAINDER — RANGE-with-offset frame bounds grounded
/// in PG19's in_range family (float8/float4, int, numeric, date /
/// time / timestamp / timestamptz / interval), PG's Bentley–McIlroy
/// qsort peer permutation for window and outer sorts, ROWS frames
/// that are legitimately empty, huge ROWS offsets, EXCLUDE/GROUPS
/// correctness, ntile(NULL) / nth_value edge arguments, lag/lead
/// NULL and negative offsets, and sum/avg over intervals.
/// Ground truth: PG19 nodeWindowAgg.c, sort_template.h,
/// utils/adt/{float,numeric,date,timestamp}.c (in_range_*),
/// windowfuncs.c; vendored window suite. Scope:
/// hidden_files/v251/scope.md.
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
    run(eng, sql).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message));
}

fn err(eng: &mut Engine, sql: &str) -> ExecError {
    match run(eng, sql) {
        Ok(_) => panic!("{sql} -> expected error, got success"),
        Err(e) => e,
    }
}

fn col0(eng: &mut Engine, sql: &str) -> Vec<String> {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => rows
            .iter()
            .map(|r| r[0].to_text().unwrap_or("NULL".to_string()))
            .collect(),
        other => panic!("expected Select for {sql} -> {other:?}"),
    }
}

fn col1(eng: &mut Engine, sql: &str) -> Vec<String> {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => rows
            .iter()
            .map(|r| r[1].to_text().unwrap_or("NULL".to_string()))
            .collect(),
        other => panic!("expected Select for {sql} -> {other:?}"),
    }
}

#[test]
fn v251_rows_frames_that_are_empty() {
    let mut eng = engine();
    // ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING: the first row's
    // frame is empty (PG19 returns NULL, not the clamped
    // current-row value the pre-v2.51 span computation produced);
    // row 2's frame is just row 1.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT sum(x) OVER (ORDER BY x ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) \
             FROM (VALUES (10),(20),(30),(40)) t(x)"
        ),
        vec!["NULL", "10", "30", "50"]
    );
    // A huge FOLLOWING start offset pushes every frame past the
    // partition end: all sums NULL.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT sum(x) OVER (ORDER BY x ROWS BETWEEN 9223372036854775807 FOLLOWING \
             AND 1 FOLLOWING) FROM (VALUES (10),(20)) t(x)"
        ),
        vec!["NULL", "NULL"]
    );
    // A frame entirely past the partition end (2 FOLLOWING ..
    // 1 FOLLOWING on a 2-row partition) is empty for every row.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT sum(x) OVER (ORDER BY x ROWS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) \
             FROM (VALUES (10),(20)) t(x)"
        ),
        vec!["NULL", "NULL"]
    );
}

#[test]
fn v251_range_offset_desc_and_overflow_edges() {
    let mut eng = engine();
    // DESC inverts the offset directions (PG19 flips sub/less):
    // for key 4 the frame holds keys in [-1, 4] = {4, 1}, whose
    // last row in DESC window order is 1.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT last_value(x) OVER (ORDER BY x DESC RANGE BETWEEN CURRENT ROW \
             AND 5 FOLLOWING) FROM (VALUES (1),(4),(9),(20)) t(x)"
        ),
        vec!["1", "1", "4", "20"]
    );
    // An offset wider than the int4 range must not overflow the
    // boundary arithmetic (exact i128 math, as in PG19's in_range
    // overflow rule): every frame extends to the partition's last
    // row in DESC order (key 1).
    assert_eq!(
        col0(
            &mut eng,
            "SELECT last_value(x) OVER (ORDER BY x DESC RANGE BETWEEN CURRENT ROW \
             AND 2147450885 FOLLOWING) FROM (VALUES (1),(4),(9)) t(x)"
        ),
        vec!["1", "1", "1"]
    );
    // ASC sanity: RANGE 3 PRECEDING .. CURRENT ROW on ints.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT sum(x) OVER (ORDER BY x RANGE BETWEEN 3 PRECEDING AND CURRENT ROW) \
             FROM (VALUES (1),(4),(9),(20)) t(x)"
        ),
        vec!["1", "5", "9", "20"]
    );
}

#[test]
fn v251_range_float_nan_and_infinity_keys() {
    let mut eng = engine();
    // PG19 float in_range: NaN sorts above all non-NaN values and
    // equals itself; +Infinity equals itself. With the default
    // frame (UNBOUNDED PRECEDING .. CURRENT ROW peer group), the
    // sorted order 1.5, 2.5, Inf, NaN makes each row's last_value
    // its own id — the NaN row sees the whole partition, the Inf
    // row everything but NaN.
    assert_eq!(
        col1(
            &mut eng,
            "SELECT id, last_value(id) OVER (ORDER BY f) FROM \
             (VALUES (1, 1.5::float8), (2, 'NaN'::float8), (3, 'Infinity'::float8), \
             (4, 2.5::float8)) t(id, f)"
        ),
        vec!["1", "2", "3", "4"]
    );
    // A numeric key with a float8-cast offset has no in_range
    // function in PG19 (42883); a bare decimal literal is numeric
    // and works.
    let e = err(
        &mut eng,
        "SELECT sum(x) OVER (ORDER BY x RANGE BETWEEN 1.5::float8 PRECEDING AND CURRENT ROW) \
         FROM (VALUES (1.5::numeric), (2.5::numeric)) t(x)",
    );
    assert_eq!(e.code, "42883");
    assert_eq!(
        col0(
            &mut eng,
            "SELECT sum(x) OVER (ORDER BY x RANGE BETWEEN 1.5 PRECEDING AND CURRENT ROW) \
             FROM (VALUES (1.5::numeric), (2.5::numeric)) t(x)"
        ),
        vec!["1.5", "4.0"]
    );
}

#[test]
fn v251_range_temporal_and_infinite_interval_offsets() {
    let mut eng = engine();
    // 'infinity' interval offsets on timestamptz must not raise;
    // every row's frame spans the whole partition.
    assert_eq!(
        col1(
            &mut eng,
            "SELECT id, last_value(id) OVER (ORDER BY ts RANGE BETWEEN \
             'infinity'::interval PRECEDING AND 'infinity'::interval FOLLOWING) FROM \
             (VALUES (1, '2001-01-01'::timestamptz), (2, '2003-01-01'::timestamptz), \
             (3, 'infinity'::timestamptz)) t(id, ts)"
        ),
        vec!["3", "3", "3"]
    );
    // Interval ORDER BY keys with interval offsets.
    assert_eq!(
        col1(
            &mut eng,
            "SELECT id, last_value(id) OVER (ORDER BY v RANGE BETWEEN \
             '1 year'::interval PRECEDING AND '1 year'::interval FOLLOWING) FROM \
             (VALUES (1, '1 year'::interval), (2, '2 years'::interval), \
             (3, '9 years'::interval)) t(id, v)"
        ),
        vec!["2", "2", "3"]
    );
    // Date keys with interval offsets (promoted to timestamps).
    assert_eq!(
        col1(
            &mut eng,
            "SELECT id, sum(id) OVER (ORDER BY d RANGE BETWEEN \
             '10 days'::interval PRECEDING AND CURRENT ROW) FROM \
             (VALUES (1, '2001-01-01'::date), (2, '2001-01-05'::date), \
             (3, '2001-02-01'::date)) t(id, d)"
        ),
        vec!["1", "3", "3"]
    );
}

#[test]
fn v251_ntile_null_and_nth_value_edges() {
    let mut eng = engine();
    // ntile(NULL): PG19 returns NULL for every row, no error.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT ntile(NULL) OVER (ORDER BY x) FROM (VALUES (1),(2),(3)) t(x)"
        ),
        vec!["NULL", "NULL", "NULL"]
    );
    // nth_value(x, 0) is 22003.
    let e = err(
        &mut eng,
        "SELECT nth_value(x, 0) OVER (ORDER BY x) FROM (VALUES (1),(2)) t(x)",
    );
    assert_eq!(e.code, "22003");
    // nth_value(x, NULL) yields NULL, not an error.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT nth_value(x, NULL) OVER (ORDER BY x) FROM (VALUES (1),(2)) t(x)"
        ),
        vec!["NULL", "NULL"]
    );
}

#[test]
fn v251_lag_lead_null_and_negative_offsets() {
    let mut eng = engine();
    // NULL offset: result is NULL (PG19 leadlag_common), no error.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT lag(x, NULL) OVER (ORDER BY x) FROM (VALUES (1),(2)) t(x)"
        ),
        vec!["NULL", "NULL"]
    );
    // Negative lead offset navigates backwards (== lag 1).
    assert_eq!(
        col0(
            &mut eng,
            "SELECT lead(x, -1, -9) OVER (ORDER BY x) FROM (VALUES (1),(2),(3)) t(x)"
        ),
        vec!["-9", "1", "2"]
    );
    // Negative lag offset navigates forwards (== lead 1).
    assert_eq!(
        col0(
            &mut eng,
            "SELECT lag(x, -1, -9) OVER (ORDER BY x) FROM (VALUES (1),(2),(3)) t(x)"
        ),
        vec!["2", "3", "-9"]
    );
}

#[test]
fn v251_sum_avg_interval_plain_and_window() {
    let mut eng = engine();
    // Plain aggregates over intervals (PG19 interval_sum/avg).
    assert_eq!(
        col0(
            &mut eng,
            "SELECT sum(v) FROM (VALUES ('1 sec'::interval), ('2 sec'::interval), \
             (NULL::interval)) t(v)"
        ),
        vec!["00:00:03"]
    );
    assert_eq!(
        col0(
            &mut eng,
            "SELECT avg(v) FROM (VALUES ('1 sec'::interval), ('2 sec'::interval)) t(v)"
        ),
        vec!["00:00:01.5"]
    );
    // Windowed forms share the machinery.
    assert_eq!(
        col1(
            &mut eng,
            "SELECT i, sum(v) OVER (ORDER BY i ROWS BETWEEN CURRENT ROW \
             AND UNBOUNDED FOLLOWING) FROM \
             (VALUES (1, '1 sec'::interval), (2, '2 sec'::interval), (3, NULL::interval)) t(i, v) \
             ORDER BY i"
        ),
        vec!["00:00:03", "00:00:02", "NULL"]
    );
    // Infinities: a single sign wins; mixed signs are 22008.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT sum(v) FROM (VALUES ('infinity'::interval), ('1 sec'::interval)) t(v)"
        ),
        vec!["infinity"]
    );
    let e = err(
        &mut eng,
        "SELECT sum(v) FROM (VALUES ('infinity'::interval), ('-infinity'::interval)) t(v)",
    );
    assert_eq!(e.code, "22008");
}

#[test]
fn v251_exclude_and_groups_frames() {
    let mut eng = engine();
    // EXCLUDE GROUP removes the current row's peers from the
    // (explicit full) frame; the remaining rows are the non-peers.
    assert_eq!(
        col1(
            &mut eng,
            "SELECT x, sum(x) OVER (ORDER BY g ROWS BETWEEN UNBOUNDED PRECEDING \
             AND UNBOUNDED FOLLOWING EXCLUDE GROUP) FROM \
             (VALUES (1, 100), (1, 200), (2, 30)) t(g, x) ORDER BY g, x"
        ),
        vec!["30", "30", "300"]
    );
    // GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW counts peer
    // groups: both rows of group 1 see the whole group (300).
    assert_eq!(
        col1(
            &mut eng,
            "SELECT x, sum(x) OVER (ORDER BY g GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) \
             FROM (VALUES (1, 100), (1, 200), (2, 300), (3, 400)) t(g, x) ORDER BY g, x"
        ),
        vec!["300", "300", "600", "700"]
    );
}

#[test]
fn v251_peer_order_is_pg_qsort_not_stable() {
    let mut eng = engine();
    // The tenk1-shaped case from the window suite: partition by
    // four ORDER BY ten over the 10 rows with unique2 < 10 in
    // physical order; PG19's qsort chain (window sort, then the
    // outer ORDER BY sort) yields exactly this lag sequence.
    ok(
        &mut eng,
        "CREATE TABLE v251_t (unique1 int, ten int, four int, unique2 int)",
    );
    for (u1, ten, four, u2) in [
        (8800, 0, 0, 0),
        (1891, 1, 3, 1),
        (3420, 0, 0, 2),
        (9850, 0, 2, 3),
        (7164, 4, 0, 4),
        (8009, 9, 1, 5),
        (5057, 7, 1, 6),
        (6701, 1, 1, 7),
        (4321, 1, 1, 8),
        (3043, 3, 3, 9),
    ] {
        ok(
            &mut eng,
            &format!("INSERT INTO v251_t VALUES ({u1}, {ten}, {four}, {u2})"),
        );
    }
    assert_eq!(
        col0(
            &mut eng,
            "SELECT lag(ten, four, 0.7) OVER (PARTITION BY four ORDER BY ten) \
             FROM v251_t WHERE unique2 < 10 ORDER BY four, ten"
        ),
        vec!["0", "0", "4", "0.7", "1", "1", "7", "0.7", "0.7", "0.7"]
    );
}
