/// v2.55: FOREIGN_KEY RESIDUE — CREATE SCHEMA element scoping and
/// storage-key resolution, partitioned-FK semantics (ADD PK via
/// ALTER, ATTACHed-leaf FK targets, cross-partition move RI
/// treatment, ancestor SET DEFAULT, 0A000 move refusal), the
/// pg_constraint conparent clone matrix (referenced-side ref_clones
/// and referencing-side parent linkage), ALTER CONSTRAINT 55000 on
/// clones, pg_catalog-qualified catalog resolution, and
/// pg_describe_object for constraints. Ground truth: PG19
/// foreign_key regression suite (expected/foreign_key.out).
/// Scope: hidden_files/v255/scope.md.
///
/// The tranche-3 undo fix (restored AlterTable versions keep their
/// original position; DropTable undo revives the LAST version) is
/// exercised by the conformance suite's DROP-tree + ROLLBACK flow;
/// the exec harness here discards per-statement write sets, so it
/// is not unit-tested at this layer.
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
    match run(eng, sql) {
        Ok(_) => {}
        Err(e) => panic!("{sql} -> {} {}", e.code, e.message),
    }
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
fn v255_schema_elements_land_in_schema() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE SCHEMA s1 CREATE TABLE pk (a int PRIMARY KEY) CREATE TABLE fk (a int REFERENCES pk)",
    );
    // The elements live in s1: resolvable qualified, and the same
    // leaf names are free in another schema.
    ok(&mut eng, "INSERT INTO s1.pk VALUES (1)");
    ok(&mut eng, "INSERT INTO s1.fk VALUES (1)");
    ok(
        &mut eng,
        "CREATE SCHEMA s2 CREATE TABLE pk (a int PRIMARY KEY) CREATE TABLE fk (a int REFERENCES pk)",
    );
    ok(&mut eng, "INSERT INTO s2.pk VALUES (5)");
    assert_eq!(one(&mut eng, "SELECT a FROM s1.pk"), "1");
    assert_eq!(one(&mut eng, "SELECT a FROM s2.pk"), "5");
    // DROP SCHEMA CASCADE removes exactly that schema's objects.
    ok(&mut eng, "DROP SCHEMA s1 CASCADE");
    assert_eq!(err_code(&mut eng, "SELECT a FROM s1.pk"), "42P01");
    assert_eq!(one(&mut eng, "SELECT a FROM s2.pk"), "5");
}

#[test]
fn v255_search_path_scoped_resolution() {
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA sc");
    ok(&mut eng, "CREATE TABLE sc.t (a int)");
    // A same-leaf table in public coexists with the schema'd one.
    ok(&mut eng, "CREATE TABLE t (a int)");
    ok(&mut eng, "INSERT INTO sc.t VALUES (1)");
    ok(&mut eng, "INSERT INTO t VALUES (2)");
    // The session search path (the storage thread-local the server
    // installs per statement) scopes bare-name resolution.
    crate::storage::set_search_path(Some("sc"));
    assert_eq!(one(&mut eng, "SELECT a FROM t"), "1");
    crate::storage::set_search_path(None);
    assert_eq!(one(&mut eng, "SELECT a FROM t"), "2");
}

#[test]
fn v255_ref_clone_matrix_names_and_parents() {
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA s5");
    ok(
        &mut eng,
        "CREATE TABLE s5.pk (a int PRIMARY KEY) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s5.pk1 PARTITION OF s5.pk FOR VALUES IN (1, 2) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s5.pk11 PARTITION OF s5.pk1 FOR VALUES IN (1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s5.fk (a int REFERENCES s5.pk) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s5.fk1 PARTITION OF s5.fk FOR VALUES IN (1, 2) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s5.fk11 PARTITION OF s5.fk1 FOR VALUES IN (1)",
    );
    // Referenced-side clones: one row per referenced partition on
    // the root FK's table, uniquified names, conparentid chaining
    // through the parent partition's clone.
    let rows = col(
        &mut eng,
        "SELECT conname || '|' || confrelid::regclass::text || '|' || conparentid \
         FROM pg_constraint WHERE contype='f' AND conrelid='s5.fk'::regclass \
         ORDER BY conname",
        0,
    );
    assert_eq!(rows.len(), 3);
    assert!(rows[0].starts_with("fk_a_fkey|s5.pk|0"), "{rows:?}");
    assert!(rows[1].starts_with("fk_a_fkey_1|s5.pk1|"), "{rows:?}");
    assert!(!rows[1].ends_with("|0"), "{rows:?}");
    assert!(rows[2].starts_with("fk_a_fkey_2|s5.pk11|"), "{rows:?}");
    // Referencing-side clones: the child FK rows point at the
    // parent partition's FK row.
    let parents = col(
        &mut eng,
        "SELECT conrelid::regclass::text || '|' || (conparentid <> 0)::text \
         FROM pg_constraint WHERE contype='f' ORDER BY 1",
        0,
    );
    assert!(parents.contains(&"s5.fk|false".to_string()), "{parents:?}");
    assert!(parents.contains(&"s5.fk1|true".to_string()), "{parents:?}");
    assert!(parents.contains(&"s5.fk11|true".to_string()), "{parents:?}");
}

#[test]
fn v255_alter_constraint_on_clone_is_55000() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE pt (f1 int, f2 int, PRIMARY KEY (f1, f2)) PARTITION BY LIST (f1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1) PARTITION BY LIST (f2)",
    );
    ok(
        &mut eng,
        "CREATE TABLE pt11 PARTITION OF pt1 FOR VALUES IN (1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE ref (f1 int, f2 int) PARTITION BY LIST (f1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE ref1 PARTITION OF ref FOR VALUES IN (1) PARTITION BY LIST (f2)",
    );
    ok(
        &mut eng,
        "CREATE TABLE ref11 PARTITION OF ref1 FOR VALUES IN (1)",
    );
    ok(
        &mut eng,
        "ALTER TABLE ref ADD FOREIGN KEY (f1, f2) REFERENCES pt",
    );
    // ADD propagation clones keep the parent's constraint name.
    assert_eq!(
        one(
            &mut eng,
            "SELECT conname FROM pg_constraint WHERE conrelid='ref11'::regclass AND contype='f'"
        ),
        "ref_f1_f2_fkey"
    );
    // Altering the clone is refused as derived (PG19 55000).
    assert_eq!(
        err_code(
            &mut eng,
            "ALTER TABLE ref11 ALTER CONSTRAINT ref_f1_f2_fkey DEFERRABLE"
        ),
        "55000"
    );
    // Altering the root FK is fine.
    ok(
        &mut eng,
        "ALTER TABLE ref ALTER CONSTRAINT ref_f1_f2_fkey DEFERRABLE",
    );
}

#[test]
fn v255_fk_referencing_attached_partition() {
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA s11");
    ok(
        &mut eng,
        "CREATE TABLE s11.pk (a int PRIMARY KEY) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s11.pk1 PARTITION OF s11.pk FOR VALUES IN (1, 2) PARTITION BY LIST (a)",
    );
    ok(&mut eng, "CREATE TABLE s11.pk11 (a int NOT NULL)");
    ok(
        &mut eng,
        "ALTER TABLE s11.pk1 ATTACH PARTITION s11.pk11 FOR VALUES IN (1)",
    );
    ok(&mut eng, "CREATE TABLE s11.fk (a int)");
    // The ATTACHed leaf carries no local PK clone; the key is
    // inherited from the partitioned ancestors (PG materializes a
    // clone, so the reference is legal).
    ok(
        &mut eng,
        "ALTER TABLE s11.fk ADD CONSTRAINT fkey FOREIGN KEY (a) REFERENCES s11.pk11 (a)",
    );
    ok(&mut eng, "INSERT INTO s11.pk VALUES (1)");
    ok(&mut eng, "INSERT INTO s11.fk VALUES (1)");
    assert_eq!(err_code(&mut eng, "INSERT INTO s11.fk VALUES (7)"), "23503");
}

#[test]
fn v255_move_out_of_referenced_leaf_is_delete() {
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA m1");
    ok(
        &mut eng,
        "CREATE TABLE m1.pk (a int PRIMARY KEY) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m1.pk1 PARTITION OF m1.pk FOR VALUES IN (1, 2) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m1.pk11 PARTITION OF m1.pk1 FOR VALUES IN (1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m1.pk12 PARTITION OF m1.pk1 FOR VALUES IN (2)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m1.fk (a int REFERENCES m1.pk11 ON UPDATE CASCADE ON DELETE CASCADE)",
    );
    ok(&mut eng, "INSERT INTO m1.pk VALUES (1)");
    ok(&mut eng, "INSERT INTO m1.fk VALUES (1)");
    // Moving the row out of the referenced leaf deletes it from
    // that relation: ON DELETE CASCADE removes the child row.
    ok(&mut eng, "UPDATE m1.pk SET a = 2 WHERE a = 1");
    assert_eq!(one(&mut eng, "SELECT count(*) FROM m1.fk"), "0");
    // A move that stays inside the referenced relation (the root)
    // keeps ON UPDATE CASCADE semantics.
    ok(
        &mut eng,
        "CREATE TABLE m1.fk2 (a int REFERENCES m1.pk ON UPDATE CASCADE)",
    );
    ok(&mut eng, "INSERT INTO m1.fk2 VALUES (2)");
    ok(&mut eng, "UPDATE m1.pk SET a = 1 WHERE a = 2");
    assert_eq!(one(&mut eng, "SELECT a FROM m1.fk2"), "1");
}

#[test]
fn v255_move_referencing_nonroot_ancestor_refused() {
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA m2");
    ok(
        &mut eng,
        "CREATE TABLE m2.pk (a int PRIMARY KEY) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m2.pk1 PARTITION OF m2.pk FOR VALUES IN (1, 2) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m2.pk11 PARTITION OF m2.pk1 FOR VALUES IN (1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m2.pk12 PARTITION OF m2.pk1 FOR VALUES IN (2)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m2.fk (a int REFERENCES m2.pk1 ON UPDATE CASCADE)",
    );
    ok(&mut eng, "INSERT INTO m2.pk VALUES (1)");
    // Root update moving a row out of pk11: pk1 is a non-root
    // ancestor directly referenced -> 0A000 (PG19
    // ExecCrossPartitionUpdate).
    assert_eq!(
        err_code(&mut eng, "UPDATE m2.pk SET a = 2 WHERE a = 1"),
        "0A000"
    );
    // Updating through pk1 directly is allowed.
    ok(&mut eng, "UPDATE m2.pk1 SET a = 2 WHERE a = 1");
}

#[test]
fn v255_set_default_uses_ancestor_default() {
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA m3");
    ok(
        &mut eng,
        "CREATE TABLE m3.pk (a int PRIMARY KEY) PARTITION BY RANGE (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m3.pk1 PARTITION OF m3.pk FOR VALUES FROM (0) TO (100)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m3.fk (a int DEFAULT 42) PARTITION BY RANGE (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE m3.fk1 PARTITION OF m3.fk FOR VALUES FROM (0) TO (100)",
    );
    ok(
        &mut eng,
        "ALTER TABLE m3.fk ADD FOREIGN KEY (a) REFERENCES m3.pk ON UPDATE SET DEFAULT",
    );
    ok(&mut eng, "INSERT INTO m3.pk VALUES (42), (7)");
    ok(&mut eng, "INSERT INTO m3.fk VALUES (7)");
    // The leaf column carries no default of its own in the stored
    // clone path; the ancestor's default (42) applies and the row
    // survives pointing at the existing key.
    ok(&mut eng, "UPDATE m3.pk SET a = 8 WHERE a = 7");
    assert_eq!(one(&mut eng, "SELECT a FROM m3.fk"), "42");
}

#[test]
fn v255_regclass_display_and_describe_object() {
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA s9");
    ok(&mut eng, "CREATE TABLE s9.pk (a int PRIMARY KEY)");
    ok(&mut eng, "CREATE TABLE s9.fk (a int REFERENCES s9.pk)");
    // Off the search path, regclass prints the qualified name.
    assert_eq!(one(&mut eng, "SELECT 's9.pk'::regclass::text"), "s9.pk");
    crate::storage::set_search_path(Some("s9"));
    assert_eq!(one(&mut eng, "SELECT 's9.pk'::regclass::text"), "pk");
    crate::storage::set_search_path(None);
    // pg_catalog-qualified catalog references resolve, and
    // pg_describe_object describes a constraint like PG19.
    assert_eq!(
        one(
            &mut eng,
            "SELECT pg_describe_object('pg_constraint'::regclass, oid, 0) \
             FROM pg_catalog.pg_constraint WHERE contype='f'"
        ),
        "constraint fk_a_fkey on table s9.fk"
    );
}

#[test]
fn v255_fk_checks_under_schema() {
    // FK identity/resolution in a non-public schema: the child
    // check, the parent-side cascade, and the deferred-queue
    // canonicalization all key constraints by storage key (the
    // fkpart9 failures came from as-written names missing the
    // schema'd entries). Transaction-level deferred firing is
    // covered by the conformance suite (fkpart9 section); here the
    // immediate paths run under qualified names.
    let mut eng = engine();
    ok(&mut eng, "CREATE SCHEMA s10");
    ok(
        &mut eng,
        "CREATE TABLE s10.pk (a int PRIMARY KEY) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s10.pk1 PARTITION OF s10.pk FOR VALUES IN (1, 2) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s10.pk11 PARTITION OF s10.pk1 FOR VALUES IN (1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s10.pk12 PARTITION OF s10.pk1 FOR VALUES IN (2)",
    );
    ok(
        &mut eng,
        "CREATE TABLE s10.fk (a int REFERENCES s10.pk ON UPDATE CASCADE ON DELETE CASCADE DEFERRABLE INITIALLY IMMEDIATE)",
    );
    ok(&mut eng, "INSERT INTO s10.pk VALUES (1)");
    ok(&mut eng, "INSERT INTO s10.fk VALUES (1)");
    // v2.72: the FK check now runs after the row is applied (it is
    // an AFTER ROW trigger in PG19), so a failed check leaves the
    // row in storage until the transaction aborts — the server's
    // WriteOp undo removes it. This harness does not model that
    // undo (nor a second transaction's visibility), so the doomed
    // row is removed explicitly below to model the abort.
    assert_eq!(err_code(&mut eng, "INSERT INTO s10.fk VALUES (9)"), "23503");
    ok(&mut eng, "DELETE FROM s10.fk WHERE a = 9");
    ok(&mut eng, "UPDATE s10.pk SET a = 2 WHERE a = 1");
    assert_eq!(one(&mut eng, "SELECT a FROM s10.fk"), "2");
    ok(&mut eng, "DELETE FROM s10.pk WHERE a = 2");
    assert_eq!(one(&mut eng, "SELECT count(*) FROM s10.fk"), "0");
}
