/// v2.52: PARTITION_JOIN execution fixes — whole-row Vars over
/// null-extended outer-join rows, chained FULL JOIN ... USING with
/// renamed column lists, WHERE pushdown across outer-join boundaries,
/// WHERE-conjunct predicates for comma joins, and chained IN
/// subqueries in the hashed-IN path. Ground truth: PG19
/// partition_join regression suite (expected/partition_join.out) and
/// the varnullingrels whole-row rule. Scope:
/// hidden_files/v252/scope.md.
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

fn col(eng: &mut Engine, sql: &str, idx: usize) -> Vec<String> {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => rows
            .iter()
            .map(|r| r[idx].to_text().unwrap_or("NULL".to_string()))
            .collect(),
        other => panic!("expected Select for {sql} -> {other:?}"),
    }
}

fn col0(eng: &mut Engine, sql: &str) -> Vec<String> {
    col(eng, sql, 0)
}

/// v2.52 (#1): a whole-row reference to the null-extended side of a
/// LEFT JOIN is the SQL NULL datum (PG prints an empty field), not a
/// record of NULLs (`(,,)`). Matched rows still render as records.
#[test]
fn v252_wholerow_null_extended_side_is_null() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE wr1 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO wr1 VALUES (0, 0, '0000'), (50, 0, '0050')",
    );
    ok(&mut eng, "CREATE TABLE wr2 (a int, b int, c text)");
    ok(&mut eng, "INSERT INTO wr2 VALUES (0, 0, '0000')");
    // t2 col: matched row renders as a record; the unmatched
    // (null-extended) row renders NULL.
    assert_eq!(
        col(
            &mut eng,
            "SELECT t1, t2 FROM wr1 t1 LEFT JOIN wr2 t2 ON t1.a = t2.b \
             WHERE t1.b = 0 ORDER BY t1.a",
            1
        ),
        vec!["(0,0,0000)".to_string(), "NULL".to_string()]
    );
    // And the value really is NULL for expression purposes.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT t2 IS NULL FROM wr1 t1 LEFT JOIN wr2 t2 ON t1.a = t2.b \
             WHERE t1.b = 0 ORDER BY t1.a"
        ),
        vec!["f".to_string(), "t".to_string()]
    );
}

/// v2.52 (#2): chained FULL JOIN ... USING over renamed column lists
/// must not raise 42702 on the merged columns. The second USING level's
/// generated equality references the first level's merged column,
/// whose qualifier is empty; a hidden preserved original of that
/// merged column shares the empty qualifier and used to make the
/// qualified reference ambiguous.
#[test]
fn v252_chained_full_join_using_renamed_cols() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE uj1 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO uj1 VALUES (500, 500, 'z'), (100, 100, 'y')",
    );
    ok(&mut eng, "CREATE TABLE uj2 (a int, b int, c text)");
    ok(&mut eng, "INSERT INTO uj2 VALUES (500, 500, 'z')");
    // Unqualified `a` in WHERE is the merged column; only the
    // (500,500) chain survives the BETWEEN filter.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT COUNT(*) FROM uj1 FULL JOIN uj2 p2(b,a,c) USING(a,b) \
             FULL JOIN uj2 p3(b,a,c) USING (a, b) \
             FULL JOIN uj1 p4 (a,b,c) USING (a, b) \
             WHERE a BETWEEN 490 AND 510"
        ),
        vec!["1".to_string()]
    );
}

/// v2.52 (#6): a WHERE conjunct must not be pushed into a join subtree
/// that an ancestor FULL JOIN null-extends. `coalesce(t1.a, 0)` is not
/// strict: filtering t1's rows before the FULL JOIN removes the rows
/// t3 must match, and the orphaned t3 rows reappear null-extended and
/// pass the post-join filter (25 rows instead of 15 in the suite).
#[test]
fn v252_no_where_pushdown_below_full_join() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE fj1 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO fj1 VALUES (0, 0, '0000'), (3, 3, '0003'), (4, 4, '0004')",
    );
    ok(&mut eng, "CREATE TABLE fj2 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO fj2 VALUES (3, 3, '0003'), (4, 4, '0004')",
    );
    ok(&mut eng, "CREATE TABLE fj3 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO fj3 VALUES (3, 3, '0003'), (4, 4, '0004')",
    );
    // PG: only the a=0 row survives — a=3/4 rows join fully and are
    // then filtered out; no null-extended fj3 rows may appear.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT t1.a FROM (fj1 t1 LEFT JOIN fj2 t2 \
             ON (t1.a = t2.a AND t1.c = t2.c)) \
             FULL JOIN fj3 t3 ON (t1.a = t3.a AND t1.c = t3.c) \
             WHERE coalesce(t1.a, 0) % 5 != 3 AND coalesce(t1.a, 0) % 5 != 4 \
             ORDER BY t1.a"
        ),
        vec!["0".to_string()]
    );
}

/// v2.52 (#3): chained IN subqueries with shadowed aliases are
/// uncorrelated at every level and take the hashed-IN path at every
/// level (previously the middle query re-ran per outer row and the
/// inner per middle row). Result correctness is the assertion here;
/// the suite-level timing is the performance proof.
#[test]
fn v252_chained_in_subqueries() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE ni1 (a int, b int)");
    ok(&mut eng, "INSERT INTO ni1 VALUES (10, 0), (3, 0), (99, 0)");
    ok(&mut eng, "CREATE TABLE ni2 (a int, b int)");
    ok(&mut eng, "INSERT INTO ni2 VALUES (1, 10), (2, 3)");
    ok(&mut eng, "CREATE TABLE ni3 (a int, b int, c int)");
    ok(&mut eng, "INSERT INTO ni3 VALUES (10, 10, 0), (4, 4, 1)");
    // Inner: (10+10)/2 = 10 (c=0 only). Middle: b IN {10} -> {10}.
    // Outer: a IN {10} -> just the a=10 row.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT t1.a FROM ni1 t1 WHERE t1.a IN \
             (SELECT t1.b FROM ni2 t1 WHERE t1.b IN \
             (SELECT (t1.a + t1.b)/2 FROM ni3 t1 WHERE t1.c = 0)) \
             ORDER BY t1.a"
        ),
        vec!["10".to_string()]
    );
    // A genuinely correlated IN still works through the slow path:
    // inner references the outer range by a distinct alias, so the
    // refs-only-inner check rejects the hashed path.
    ok(&mut eng, "CREATE TABLE nc1 (a int)");
    ok(&mut eng, "INSERT INTO nc1 VALUES (1), (2)");
    ok(&mut eng, "INSERT INTO ni2 VALUES (9, 1)");
    assert_eq!(
        col0(
            &mut eng,
            "SELECT o.a FROM nc1 o WHERE o.a IN \
             (SELECT i.b FROM ni2 i WHERE i.b = o.a) ORDER BY o.a"
        ),
        vec!["1".to_string()]
    );
}

/// v2.52 (#4/#5): comma joins borrow both-sides WHERE conjuncts as a
/// join predicate (hash path for equi conjuncts, per-pair filter for
/// expression conjuncts) instead of materializing the Cartesian
/// product. `cross_join_pred` shape rules, plus end-to-end results.
#[test]
fn v252_cross_join_predicate_from_where() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE cj1 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO cj1 VALUES (1, 1, '0000'), (2, 2, '0001')",
    );
    ok(&mut eng, "CREATE TABLE cj2 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO cj2 VALUES (1, 1, '0000'), (3, 3, '0003')",
    );
    ok(&mut eng, "CREATE TABLE cj3 (a int, b int, c text)");
    ok(
        &mut eng,
        "INSERT INTO cj3 VALUES (9, 9, 'A0000'), (8, 8, 'A0001')",
    );
    assert_eq!(
        col0(
            &mut eng,
            "SELECT count(*) FROM cj1 t1, cj2 t2, cj3 t3 \
             WHERE t1.b = t2.b AND t1.c = t2.c AND ltrim(t3.c, 'A') = t1.c"
        ),
        vec!["1".to_string()]
    );
    // The borrowed predicate must never change results: a conjunct
    // that is false for every pair still yields zero rows, and a
    // single-side conjunct is not borrowed (it filters after).
    assert_eq!(
        col0(
            &mut eng,
            "SELECT count(*) FROM cj1 t1, cj2 t2 \
             WHERE t1.b = t2.b AND t1.a > 100"
        ),
        vec!["0".to_string()]
    );

    // Direct shape checks on cross_join_pred.
    let schema = |qual: &str| -> Vec<QCol> {
        ["a", "b", "c"]
            .iter()
            .enumerate()
            .map(|(i, n)| QCol {
                qual: qual.to_string(),
                name: n.to_string(),
                ty: ColType::Int,
                hidden: false,
                src_ord: i as u32,
            })
            .collect()
    };
    let ls = schema("t1");
    let rs = schema("t2");
    let stmt = parse_statement(
        "SELECT 1 FROM cj1 t1, cj2 t2 WHERE t1.b = t2.b AND t1.a > 0 AND ltrim(t2.c, 'A') = t1.c",
    )
    .unwrap();
    let crate::sql::Stmt::Select(sel) = stmt else {
        panic!("expected select");
    };
    let pred = cross_join_pred(&eng.db, sel.where_.as_ref(), &ls, &rs)
        .expect("both-sides conjuncts form a predicate");
    // Only the two both-sides conjuncts are borrowed (t1.a > 0 is not).
    assert_eq!(split_conjuncts(&pred).len(), 2);
    let stmt = parse_statement("SELECT 1 FROM cj1 t1, cj2 t2 WHERE t1.a > 0").unwrap();
    let crate::sql::Stmt::Select(sel) = stmt else {
        panic!("expected select");
    };
    assert!(cross_join_pred(&eng.db, sel.where_.as_ref(), &ls, &rs).is_none());
    // System columns are provenance-resolved, not schema columns: a
    // conjunct naming one must never be borrowed (the v2.52 full run's
    // inherit regression: `a.tableoid = pg_class.oid` raised 42703
    // when pre-resolved as a join predicate).
    let stmt = parse_statement("SELECT 1 FROM cj1 t1, cj2 t2 WHERE t1.tableoid = t2.b").unwrap();
    let crate::sql::Stmt::Select(sel) = stmt else {
        panic!("expected select");
    };
    assert!(cross_join_pred(&eng.db, sel.where_.as_ref(), &ls, &rs).is_none());
    // End to end: the tableoid join still resolves via provenance.
    assert_eq!(
        col0(
            &mut eng,
            "SELECT count(*) FROM cj1 t1, cj2 t2 WHERE t1.tableoid = t2.b"
        ),
        vec!["0".to_string()]
    );
}
