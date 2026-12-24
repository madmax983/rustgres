//! v2.62: CREATE_INDEX RESIDUE — obj_description regclass-name form,
//! pg_attribute.attstattarget + index attribute rows, grouped
//! regclass casts, point/box/lseg subscripts, pg_get_indexdef
//! ruleutils deparse (casts/collations/NULLS NOT DISTINCT), unique
//! enforcement over expression index keys, the text pattern
//! comparison operators ~<~ ~<=~ ~>~ ~>=~, textcat, REINDEX INDEX on
//! temp indexes + comment survival + partitioned-index leaf rebuild
//! semantics, pg_partition_tree over an index tree, and the `name`
//! type in RETURNS TABLE signatures. Scope: hidden_files/v262/scope.md.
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

fn q1(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => match rows.first().and_then(|r| r.first()) {
            Some(v) => v.to_text().unwrap_or_else(|| "NULL".to_string()),
            None => "<no rows>".to_string(),
        },
        Ok(other) => panic!("expected select for {sql:?}, got {other:?}"),
        Err(e) => panic!("expected ok for {sql:?}, got {} {}", e.code, e.message),
    }
}

fn err_code(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Ok(_) => panic!("expected error for {sql:?}"),
        Err(e) => e.code.to_string(),
    }
}

#[test]
fn v262_pattern_comparison_operators() {
    let mut eng = engine();
    // PG19 pg_operator.dat: ~<~ ~<=~ ~>~ ~>=~ are the text/bpchar
    // pattern comparisons (raw bytewise, shorter-is-less on a
    // common prefix).
    assert_eq!(q1(&mut eng, "SELECT 'WA' ~<~ 'ZZ'"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'abc' ~<~ 'abd'"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'abd' ~<~ 'abc'"), "f");
    assert_eq!(q1(&mut eng, "SELECT 'abc' ~<=~ 'abc'"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'abd' ~>~ 'abc'"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'abc' ~>=~ 'abc'"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'ab' ~<~ 'abc'"), "t");
    assert_eq!(q1(&mut eng, "SELECT NULL ~<~ 'abc' IS NULL"), "t");
}

#[test]
fn v262_geo_subscripts() {
    let mut eng = engine();
    // box[0] is the high point, box[1] the low point; point[0]=x,
    // point[1]=y (PG19 geo_ops subscript support).
    assert_eq!(
        q1(&mut eng, "SELECT ('(200,200),(2000,1000)'::box)[0]"),
        "(2000,1000)"
    );
    assert_eq!(
        q1(&mut eng, "SELECT ('(200,200),(2000,1000)'::box)[1]"),
        "(200,200)"
    );
    assert_eq!(q1(&mut eng, "SELECT ('(1,2)'::point)[0]"), "1");
    assert_eq!(q1(&mut eng, "SELECT ('(1,2)'::point)[1]"), "2");
    assert_eq!(
        q1(&mut eng, "SELECT (('(200,200),(2000,1000)'::box)[0])[1]"),
        "1000"
    );
    // A subscript on a non-subscriptable type is 42804.
    assert_eq!(err_code(&mut eng, "SELECT ('(1,2)'::circle)[0]"), "42804");
}

#[test]
fn v262_textcat_builtin() {
    let mut eng = engine();
    assert_eq!(q1(&mut eng, "SELECT textcat('a', 'b')"), "ab");
    assert_eq!(q1(&mut eng, "SELECT textcat(NULL, 'b') IS NULL"), "t");
    assert_eq!(q1(&mut eng, "SELECT textcat('a', NULL) IS NULL"), "t");
}

#[test]
fn v262_obj_description_regclass_name() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE tdesc (i int)");
    ok(&mut eng, "CREATE INDEX tdesc_idx ON tdesc (i)");
    assert_eq!(
        q1(
            &mut eng,
            "SELECT obj_description('tdesc_idx'::regclass, 'pg_class') IS NULL"
        ),
        "t"
    );
    ok(&mut eng, "COMMENT ON INDEX tdesc_idx IS 'idx comment'");
    assert_eq!(
        q1(
            &mut eng,
            "SELECT obj_description('tdesc_idx'::regclass, 'pg_class')"
        ),
        "idx comment"
    );
    // An unknown first argument is 42883 (function does not exist
    // shape PG gives for a bad class name is via the regclass cast;
    // a bad catalog name is 42883 too).
    assert_eq!(
        err_code(
            &mut eng,
            "SELECT obj_description('tdesc_idx'::regclass, 'pg_nope')"
        ),
        "42883"
    );
    // PG19: an empty-string comment removes the comment.
    ok(&mut eng, "COMMENT ON INDEX tdesc_idx IS ''");
    assert_eq!(
        q1(
            &mut eng,
            "SELECT obj_description('tdesc_idx'::regclass, 'pg_class') IS NULL"
        ),
        "t"
    );
}

#[test]
fn v262_reindex_preserves_index_comment() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE trc (i int)");
    ok(&mut eng, "CREATE INDEX trc_idx ON trc (i)");
    ok(&mut eng, "COMMENT ON INDEX trc_idx IS 'keep me'");
    ok(&mut eng, "REINDEX INDEX trc_idx");
    assert_eq!(
        q1(
            &mut eng,
            "SELECT obj_description('trc_idx'::regclass, 'pg_class')"
        ),
        "keep me"
    );
    ok(&mut eng, "REINDEX TABLE trc");
    assert_eq!(
        q1(
            &mut eng,
            "SELECT obj_description('trc_idx'::regclass, 'pg_class')"
        ),
        "keep me"
    );
}

#[test]
fn v262_attstattarget_and_index_attribute_rows() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE tas (c1 int, c2 text)");
    ok(&mut eng, "CREATE INDEX tas_i ON tas (c1)");
    ok(&mut eng, "CREATE INDEX tas_e ON tas ((c1::text))");
    // Plain columns and index keys default to NULL attstattarget
    // (pg_attribute.h: BKI_DEFAULT(_null_) BKI_FORCE_NULL).
    assert_eq!(
        q1(
            &mut eng,
            "SELECT attstattarget IS NULL FROM pg_attribute \
             WHERE attrelid = 'tas'::regclass AND attname = 'c1'"
        ),
        "t"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT attstattarget IS NULL FROM pg_attribute \
             WHERE attrelid = 'tas_i'::regclass AND attnum = 1"
        ),
        "t"
    );
    // Expression keys are named ?column?.
    assert_eq!(
        q1(
            &mut eng,
            "SELECT attname FROM pg_attribute \
             WHERE attrelid = 'tas_e'::regclass AND attnum = 1"
        ),
        "?column?"
    );
    ok(
        &mut eng,
        "ALTER INDEX tas_e ALTER COLUMN 1 SET STATISTICS 100",
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT attstattarget FROM pg_attribute \
             WHERE attrelid = 'tas_e'::regclass AND attnum = 1"
        ),
        "100"
    );
}

#[test]
fn v262_analyze_expr_stats_predicate_and_target_rules() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE tstat (c1 int, c2 boolean)");
    ok(
        &mut eng,
        "INSERT INTO tstat VALUES (1, false), (2, true), (3, false)",
    );
    ok(&mut eng, "CREATE INDEX tstat_t ON tstat ((c1::text))");
    ok(&mut eng, "CREATE INDEX tstat_u ON tstat ((1 / c1))");
    // Partial expression index whose predicate excludes every row
    // ('-H' >= 'true'/'false' is false under C collation): PG19
    // compute_index_stats stores no row when numindexrows == 0 —
    // this is the create_index concur_exprs_index_pred_2 case.
    ok(
        &mut eng,
        "CREATE INDEX tstat_p ON tstat ((1 / c1)) \
         WHERE ('-H') >= (c2::text) COLLATE \"C\"",
    );
    ok(&mut eng, "ANALYZE tstat");
    // Untargeted expression indexes DO get pg_statistic rows
    // (stats_import's is_odd); attstattarget NULL means default.
    assert_eq!(
        q1(
            &mut eng,
            "SELECT count(*) FROM pg_statistic \
             WHERE starelid = 'tstat_t'::regclass"
        ),
        "1"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT count(*) FROM pg_statistic \
             WHERE starelid = 'tstat_u'::regclass"
        ),
        "1"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT count(*) FROM pg_statistic \
             WHERE starelid = 'tstat_p'::regclass"
        ),
        "0"
    );
    // SET STATISTICS 0 disables collection for that index column.
    ok(
        &mut eng,
        "ALTER INDEX tstat_u ALTER COLUMN 1 SET STATISTICS 0",
    );
    ok(&mut eng, "ANALYZE tstat");
    assert_eq!(
        q1(
            &mut eng,
            "SELECT count(*) FROM pg_statistic \
             WHERE starelid = 'tstat_u'::regclass"
        ),
        "0"
    );
}

#[test]
fn v262_grouped_regclass_cast() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE tgr (c1 int)");
    ok(&mut eng, "INSERT INTO tgr VALUES (1), (2)");
    ok(&mut eng, "ANALYZE tgr");
    // The grouped path resolves regclass through the query context
    // (was 42846: cast of an integer value in eval_grouped).
    assert_eq!(
        q1(
            &mut eng,
            "SELECT starelid::regclass FROM pg_statistic \
             WHERE starelid = 'tgr'::regclass GROUP BY starelid"
        ),
        "tgr"
    );
}

#[test]
fn v262_unique_expression_index_enforced() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE tue (f1 text, f2 text)");
    ok(
        &mut eng,
        "CREATE UNIQUE INDEX tue_i ON tue (textcat(f1, f2))",
    );
    ok(&mut eng, "INSERT INTO tue VALUES ('AB', 'CD')");
    // 'ABC' || 'D' collides with 'AB' || 'CD' under the expression.
    assert_eq!(
        err_code(&mut eng, "INSERT INTO tue VALUES ('ABC', 'D')"),
        "23505"
    );
    ok(&mut eng, "INSERT INTO tue VALUES ('AB', 'CE')");
    // NULL expression parts are exempt (plain UNIQUE semantics).
    ok(&mut eng, "CREATE TABLE tue2 (f1 text, f2 text)");
    ok(&mut eng, "CREATE UNIQUE INDEX tue2_i ON tue2 ((f1 || f2))");
    ok(&mut eng, "INSERT INTO tue2 VALUES (NULL, 'x')");
    ok(&mut eng, "INSERT INTO tue2 VALUES (NULL, 'x')");
}

#[test]
fn v262_pg_get_indexdef_deparse() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE tid (c1 int, c2 boolean)");
    ok(
        &mut eng,
        "CREATE UNIQUE INDEX tid_e ON tid ((c1::text COLLATE \"C\"))",
    );
    assert_eq!(
        q1(&mut eng, "SELECT pg_get_indexdef('tid_e'::regclass)"),
        "CREATE UNIQUE INDEX tid_e ON public.tid USING btree (((c1)::text) COLLATE \"C\")"
    );
    ok(
        &mut eng,
        "CREATE UNIQUE INDEX tid_p ON tid (c1) \
         WHERE (c1::text > 500000000::text COLLATE \"C\")",
    );
    assert_eq!(
        q1(&mut eng, "SELECT pg_get_indexdef('tid_p'::regclass)"),
        "CREATE UNIQUE INDEX tid_p ON public.tid USING btree (c1) \
         WHERE ((c1)::text > ((500000000)::text COLLATE \"C\"))"
    );
    ok(
        &mut eng,
        "CREATE UNIQUE INDEX tid_nnd ON tid (c1) NULLS NOT DISTINCT",
    );
    assert_eq!(
        q1(&mut eng, "SELECT pg_get_indexdef('tid_nnd'::regclass)"),
        "CREATE UNIQUE INDEX tid_nnd ON public.tid USING btree (c1) NULLS NOT DISTINCT"
    );
}

#[test]
fn v262_reindex_temp_index() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TEMP TABLE ttx (i int)");
    ok(&mut eng, "CREATE INDEX ttx_i ON ttx (i)");
    // Temp indexes live in the session's temp index map; REINDEX
    // INDEX used to miss them (42704).
    ok(&mut eng, "REINDEX INDEX ttx_i");
}

#[test]
fn v262_partition_tree_and_relfilenode() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TABLE tp (c1 int, c2 int) PARTITION BY range (c1)",
    );
    ok(
        &mut eng,
        "CREATE TABLE tp0 PARTITION OF tp FOR VALUES FROM (0) TO (10) \
         PARTITION BY list (c2)",
    );
    ok(
        &mut eng,
        "CREATE TABLE tp01 PARTITION OF tp0 FOR VALUES IN (1)",
    );
    ok(&mut eng, "CREATE INDEX tpi ON ONLY tp (c1)");
    ok(&mut eng, "CREATE INDEX tpi0 ON ONLY tp0 (c1)");
    ok(&mut eng, "ALTER INDEX tpi ATTACH PARTITION tpi0");
    ok(&mut eng, "CREATE INDEX tpi01 ON ONLY tp01 (c1)");
    ok(&mut eng, "ALTER INDEX tpi0 ATTACH PARTITION tpi01");
    // pg_partition_tree walks an index tree like a table tree.
    assert_eq!(
        q1(&mut eng, "SELECT count(*) FROM pg_partition_tree('tpi')"),
        "3"
    );
    assert_eq!(
        q1(&mut eng, "SELECT level FROM pg_partition_tree('tpi01')"),
        "0"
    );
    // A partitioned index has relfilenode 0; a leaf index does not.
    assert_eq!(
        q1(
            &mut eng,
            "SELECT relfilenode FROM pg_class WHERE relname = 'tpi'"
        ),
        "0"
    );
    let leaf_before = q1(&mut eng, "SELECT oid FROM pg_class WHERE relname = 'tpi01'");
    let root_before = q1(&mut eng, "SELECT oid FROM pg_class WHERE relname = 'tpi'");
    ok(&mut eng, "REINDEX INDEX tpi");
    // REINDEX of a partitioned index rebuilds the leaves only.
    assert_ne!(
        q1(&mut eng, "SELECT oid FROM pg_class WHERE relname = 'tpi01'"),
        leaf_before
    );
    assert_eq!(
        q1(&mut eng, "SELECT oid FROM pg_class WHERE relname = 'tpi'"),
        root_before
    );
}

#[test]
fn v262_returns_table_name_type() {
    let mut eng = engine();
    // `name` in a RETURNS TABLE signature resolved only when rows
    // flowed (42704 before the coltype_by_name fix).
    ok(
        &mut eng,
        "CREATE FUNCTION v262_names() RETURNS TABLE (relname name, n int) \
         AS $$ BEGIN RETURN QUERY SELECT 'abc'::name, 1; END $$ LANGUAGE plpgsql",
    );
    assert_eq!(q1(&mut eng, "SELECT relname FROM v262_names()"), "abc");
}
