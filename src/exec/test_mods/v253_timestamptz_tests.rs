/// v2.53: TIMESTAMPTZ clusters A-J — date_trunc 3-arg dispatch,
/// generate_series / date_add / date_subtract over timestamptz,
/// extract on infinite values, unknown-literal AT TIME ZONE,
/// make_timestamptz numeric zones and hour-24, to_timestamp
/// infinities, and the to_char OF POSIX inversion. Ground truth:
/// PG19 timestamptz regression suite (expected/timestamptz.out).
/// Scope: hidden_files/v253/scope.md.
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

fn col(eng: &mut Engine, sql: &str, idx: usize) -> Vec<String> {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => rows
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
fn v253_date_trunc_three_arg() {
    let mut eng = engine();
    // Sydney day-trunc of 2001-02-16 20:38:40+00 is Feb 16 13:00 UTC.
    assert_eq!(
        one(
            &mut eng,
            "SELECT date_trunc('day', timestamptz '2001-02-16 20:38:40+00', \
             'Australia/Sydney') = timestamptz '2001-02-16 13:00:00+00'"
        ),
        "t"
    );
    // VET (America/Caracas, -4:00 in 2001): Feb 16 04:00 UTC.
    assert_eq!(
        one(
            &mut eng,
            "SELECT date_trunc('day', timestamptz '2001-02-16 20:38:40+00', \
             'VET') = timestamptz '2001-02-16 04:00:00+00'"
        ),
        "t"
    );
    // Infinite input passes through with a valid unit and zone.
    assert_eq!(
        one(
            &mut eng,
            "SELECT date_trunc('day', timestamptz 'infinity', 'GMT')"
        ),
        "infinity"
    );
    assert_eq!(
        err_code(
            &mut eng,
            "SELECT date_trunc('day', timestamptz '2001-02-16 20:38:40+00', \
             'No/Such_Zone')"
        ),
        "42704"
    );
    assert_eq!(
        err_code(
            &mut eng,
            "SELECT date_trunc('timezone', timestamptz '2001-02-16 20:38:40+00', \
             'GMT')"
        ),
        "22023"
    );
}

#[test]
fn v253_generate_series_timestamptz() {
    let mut eng = engine();
    // FROM form: 28 hourly rows.
    assert_eq!(
        one(
            &mut eng,
            "SELECT count(*) FROM generate_series('2020-01-01 00:00'::timestamptz, \
             '2020-01-02 03:00'::timestamptz, '1 hour'::interval)"
        ),
        "28"
    );
    // Warsaw wall-clock stepping backwards over the year boundary.
    let rows = col(
        &mut eng,
        "SELECT * FROM generate_series('2021-12-31 23:00:00+00'::timestamptz, \
         '2020-12-31 23:00:00+00'::timestamptz, '-1 month'::interval, \
         'Europe/Warsaw')",
        0,
    );
    assert_eq!(rows.len(), 13);
    assert_eq!(rows[0], "2021-12-31 23:00:00+00");
    assert_eq!(rows[12], "2020-12-31 23:00:00+00");
    // Infinite finish with LIMIT: the first rows are produced.
    let rows = col(
        &mut eng,
        "SELECT generate_series('2022-01-01 00:00'::timestamptz, \
         'infinity'::timestamptz, '1 month'::interval) LIMIT 3",
        0,
    );
    assert_eq!(
        rows,
        vec![
            "2022-01-01 00:00:00+00".to_string(),
            "2022-02-01 00:00:00+00".to_string(),
            "2022-03-01 00:00:00+00".to_string(),
        ]
    );
    // Step errors.
    assert_eq!(
        err_code(
            &mut eng,
            "SELECT * FROM generate_series('2020-01-01'::timestamptz, \
             '2020-01-02'::timestamptz, '0 hour'::interval)"
        ),
        "22023"
    );
    assert_eq!(
        err_code(
            &mut eng,
            "SELECT generate_series(timestamptz '1995-08-06 12:12:12', \
             timestamptz '1996-08-06 12:12:12', interval 'infinity')"
        ),
        "22023"
    );
}

#[test]
fn v253_date_add_subtract() {
    let mut eng = engine();
    // Warsaw: Oct 31 00:00+02 plus a day lands on Oct 31 23:00 UTC
    // (the fall-back day has 25 hours).
    assert_eq!(
        one(
            &mut eng,
            "SELECT date_add('2021-10-31 00:00:00+02'::timestamptz, \
             '1 day'::interval, 'Europe/Warsaw') = \
             timestamptz '2021-10-31 23:00:00+00'"
        ),
        "t"
    );
    assert_eq!(
        one(
            &mut eng,
            "SELECT date_subtract('2021-10-31 00:00:00+02'::timestamptz, \
             '1 day'::interval, 'Europe/Warsaw') = \
             timestamptz '2021-10-29 22:00:00+00'"
        ),
        "t"
    );
    assert_eq!(
        err_code(
            &mut eng,
            "SELECT date_add('2021-10-31 00:00:00+02'::timestamptz, \
             '1 day'::interval, 'No/Such_Zone')"
        ),
        "42704"
    );
}

#[test]
fn v253_extract_infinite() {
    let mut eng = engine();
    // Oscillating units extract as NULL from infinite values.
    assert_eq!(
        one(
            &mut eng,
            "SELECT extract(month FROM timestamptz 'infinity')"
        ),
        "NULL"
    );
    assert_eq!(
        one(&mut eng, "SELECT extract(doy FROM timestamptz '-infinity')"),
        "NULL"
    );
    // Monotonic units give infinities.
    assert_eq!(
        one(&mut eng, "SELECT extract(year FROM timestamptz 'infinity')"),
        "Infinity"
    );
    assert_eq!(
        one(
            &mut eng,
            "SELECT extract(epoch FROM timestamptz '-infinity')"
        ),
        "-Infinity"
    );
    // Unit aliases work in date_part.
    assert_eq!(
        one(
            &mut eng,
            "SELECT date_part('msec', timestamptz '2020-01-01 00:00:00.123456+00')"
        ),
        "123.456"
    );
}

#[test]
fn v253_at_time_zone_unknown_literal() {
    let mut eng = engine();
    // The literal resolves to timestamptz in the session zone
    // (UTC in this harness): 17:32:01 UTC is 12:32:01 in New York.
    assert_eq!(
        one(
            &mut eng,
            "SELECT '19970210 173201' AT TIME ZONE 'America/New_York'"
        ),
        "1997-02-10 12:32:01"
    );
    assert_eq!(
        one(
            &mut eng,
            "SELECT '19970710 173201' AT TIME ZONE 'America/New_York'"
        ),
        "1997-07-10 13:32:01"
    );
}

#[test]
fn v253_make_timestamptz_zones_and_hour24() {
    let mut eng = engine();
    // DecodeTimezone forms: direct east offsets, no POSIX flip.
    assert_eq!(
        one(
            &mut eng,
            "SELECT make_timestamptz(2010, 2, 27, 3, 45, 0, '+1:') = \
             timestamptz '2010-02-27 02:45:00+00'"
        ),
        "t"
    );
    assert_eq!(
        one(
            &mut eng,
            "SELECT make_timestamptz(2010, 2, 27, 3, 45, 0, '+100') = \
             timestamptz '2010-02-27 02:45:00+00'"
        ),
        "t"
    );
    assert_eq!(
        err_code(
            &mut eng,
            "SELECT make_timestamptz(1973, 7, 15, 8, 15, 55.33, '2')"
        ),
        "42704"
    );
    // Hour 24 rolls to the next day.
    assert_eq!(
        one(
            &mut eng,
            "SELECT make_timestamptz(1999, 12, 31, 24, 0, 0) = \
             timestamptz '2000-01-01 00:00:00+00'"
        ),
        "t"
    );
}

#[test]
fn v253_timestamp_typmod_storage() {
    let mut eng = engine();
    // PG rounds values stored into a timestamp(p) column to the
    // declared precision (AdjustTimestampForTypmod at assignment).
    run(
        &mut eng,
        "CREATE TABLE tstz2 (d1 timestamp(2) with time zone)",
    )
    .unwrap();
    run(
        &mut eng,
        "INSERT INTO tstz2 VALUES ('Mon Feb 10 17:32:01.999999 1997 PST')",
    )
    .unwrap();
    run(
        &mut eng,
        "INSERT INTO tstz2 VALUES ('Mon Feb 10 17:32:01.000001 1997 PST')",
    )
    .unwrap();
    let rows = col(
        &mut eng,
        "SELECT d1 AT TIME ZONE 'UTC' FROM tstz2 ORDER BY d1",
        0,
    );
    assert_eq!(
        rows,
        vec![
            "1997-02-11 01:32:01".to_string(),
            "1997-02-11 01:32:02".to_string(),
        ]
    );
    // A column without a precision keeps full microseconds.
    run(&mut eng, "CREATE TABLE tstz6 (d1 timestamptz)").unwrap();
    run(
        &mut eng,
        "INSERT INTO tstz6 VALUES ('Mon Feb 10 17:32:01.999999 1997 PST')",
    )
    .unwrap();
    assert_eq!(
        one(&mut eng, "SELECT d1 AT TIME ZONE 'UTC' FROM tstz6"),
        "1997-02-11 01:32:01.999999"
    );
}

#[test]
fn v253_to_timestamp_infinities() {
    let mut eng = engine();
    assert_eq!(
        one(&mut eng, "SELECT to_timestamp('Infinity'::float)"),
        "infinity"
    );
    assert_eq!(
        one(&mut eng, "SELECT to_timestamp('-Infinity'::float)"),
        "-infinity"
    );
    assert_eq!(
        err_code(&mut eng, "SELECT to_timestamp('NaN'::float)"),
        "22008"
    );
}
