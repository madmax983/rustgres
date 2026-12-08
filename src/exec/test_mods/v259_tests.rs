//! v2.59: AGGREGATES RESIDUE + USER-AGGREGATE WAL DURABILITY —
//! user aggregates are WAL-logged (RGSWAL42) so a crash restart
//! between checkpoints no longer forgets them; pg_aggregate is a
//! queryable virtual catalog; user aggregates work under OVER.
//! Scope: hidden_files/v259/scope.md.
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
        Err(e) => panic!("expected ok for {sql:?}, got {} {}", e.code, e.message),
    }
}

#[test]
fn v259_create_aggregate_stages_wal_writeop() {
    let mut eng = engine();
    let stmt = parse_statement(
        "CREATE AGGREGATE mycnt (*) (sfunc = int8inc, stype = int8, initcond = '0')",
    )
    .unwrap();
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
    execute(&mut eng, &mut ctx, &stmt).unwrap();
    assert!(
        writes
            .iter()
            .any(|w| matches!(w, WriteOp::CreateAggregate { key, .. } if key == "mycnt")),
        "CREATE AGGREGATE must stage a CreateAggregate WriteOp for WAL"
    );
    // The WAL conversion must emit a CreateAggregate record.
    let recs = crate::wal::records_for_commit(&eng, 9, &writes, 0, &[9]).unwrap();
    assert!(
        recs.iter().any(
            |r| matches!(r, crate::wal::WalRecord::CreateAggregate { key, .. } if key == "mycnt")
        ),
        "WriteOp must convert to a CreateAggregate WAL record"
    );
    // And the record must round-trip through the codec.
    let mut enc = crate::wal::Enc::new();
    for r in &recs {
        enc.record(r);
    }
    let bytes = enc.buf.clone();
    let mut dec = crate::wal::Dec::new(&bytes);
    let mut found = false;
    for _ in 0..recs.len() {
        match dec.record() {
            Ok(r) => {
                if matches!(r, crate::wal::WalRecord::CreateAggregate { .. }) {
                    found = true;
                }
            }
            Err(e) => panic!("record decode failed: {e}"),
        }
    }
    assert!(found, "CreateAggregate record must decode back");
}

#[test]
fn v259_pg_aggregate_scan_lists_user_aggregates() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE AGGREGATE myavg (numeric) (stype = internal, sfunc = numeric_avg_accum, finalfunc = numeric_avg, combinefunc = numeric_avg_combine, finalfunc_modify = shareable)",
    );
    let (schema, rows) = crate::exec::pg_aggregate_scan(&eng.db);
    assert_eq!(schema.len(), 22);
    assert_eq!(rows.len(), 1);
    let cells = &rows[0].cells;
    assert_eq!(cells[1], Value::text("myavg"));
    assert_eq!(cells[4], Value::text("numeric_avg_accum"));
    assert_eq!(cells[6], Value::text("numeric_avg_combine"));
    assert_eq!(cells[16], Value::Int(2281));
    assert_eq!(cells[13], Value::SingleChar(b's'));
}

#[test]
fn v259_user_aggregate_over_window() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE AGGREGATE mycnt (\"any\") (sfunc = int8inc_any, stype = int8, initcond = '0')",
    );
    let r = run(
        &mut eng,
        "SELECT mycnt(x) OVER (RANGE BETWEEN CURRENT ROW AND CURRENT ROW) FROM (VALUES (10), (20)) v(x)",
    )
    .unwrap();
    match r {
        ExecResult::Select { rows, .. } => {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0][0], Value::BigInt(1));
            assert_eq!(rows[1][0], Value::BigInt(1));
        }
        other => panic!("expected rows, got {other:?}"),
    }
}
