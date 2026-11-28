/// v2.50: ENUM SUBSTRATE — CREATE TYPE ... AS ENUM with float
/// sortorders, ALTER TYPE ADD VALUE (midpoint/renumber algorithm) /
/// RENAME VALUE / RENAME TO, label-validating casts (22P02),
/// position-ordered comparisons / ORDER BY / min-max, enum_first /
/// enum_last / enum_range, domains and arrays over enums, FK/RI,
/// pg_enum + pg_type synthesis, transactional safety of uncommitted
/// values (55P03), and composite/enum partition bound coercion.
/// Ground truth: PG19 src/backend/utils/adt/enum.c,
/// commands/typecmds.c (DefineEnum / AddEnumValue / RenameEnumValue),
/// utils/cache/typcache.c (check_safe_enum_use); vendored enum +
/// partition_prune suites. Scope: hidden_files/v250/scope.md.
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

fn ok_x(eng: &mut Engine, sql: &str, xid: u64) {
    run_x(eng, sql, xid).unwrap_or_else(|e| panic!("{sql} -> {} {}", e.code, e.message));
}

fn err(eng: &mut Engine, sql: &str) -> ExecError {
    match run(eng, sql) {
        Ok(_) => panic!("{sql} -> expected error, got success"),
        Err(e) => e,
    }
}

fn err_x(eng: &mut Engine, sql: &str, xid: u64) -> ExecError {
    match run_x(eng, sql, xid) {
        Ok(_) => panic!("{sql} -> expected error, got success"),
        Err(e) => e,
    }
}

fn one(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => rows[0][0].to_text().unwrap_or_default(),
        other => panic!("expected Select for {sql} -> {other:?}"),
    }
}

fn col0(eng: &mut Engine, sql: &str) -> Vec<String> {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => rows
            .iter()
            .map(|r| r[0].to_text().unwrap_or_default())
            .collect(),
        other => panic!("expected Select for {sql} -> {other:?}"),
    }
}

fn rainbow(eng: &mut Engine) {
    ok(
        eng,
        "CREATE TYPE rainbow AS ENUM ('red','orange','yellow','green','blue','purple')",
    );
}

#[test]
fn v250_create_enum_pg_enum_sortorders_and_pg_type() {
    let mut eng = engine();
    rainbow(&mut eng);
    // pg_enum rows ride the type's regtype oid; sortorders are 1..n.
    assert_eq!(
        one(
            &mut eng,
            "SELECT count(*) FROM pg_enum WHERE enumtypid = 'rainbow'::regtype"
        ),
        "6"
    );
    assert_eq!(
        col0(
            &mut eng,
            "SELECT enumlabel FROM pg_enum WHERE enumtypid = 'rainbow'::regtype ORDER BY enumsortorder"
        ),
        vec!["red", "orange", "yellow", "green", "blue", "purple"]
    );
    assert_eq!(
        col0(
            &mut eng,
            "SELECT enumsortorder FROM pg_enum WHERE enumtypid = 'rainbow'::regtype ORDER BY enumsortorder"
        ),
        vec!["1", "2", "3", "4", "5", "6"]
    );
    // pg_type carries the enum with typtype 'e'.
    assert_eq!(
        one(
            &mut eng,
            "SELECT typtype FROM pg_type WHERE typname = 'rainbow'"
        ),
        "e"
    );
    // Duplicate type / duplicate label / overlong label errors.
    let e = err(&mut eng, "CREATE TYPE rainbow AS ENUM ('a')");
    assert_eq!(e.code, "42710");
    let e = err(&mut eng, "CREATE TYPE dup AS ENUM ('a','b','a')");
    assert_eq!(e.code, "42710");
    assert!(e.message.contains("used more than once"), "{}", e.message);
    let long = "x".repeat(64);
    let e = err(&mut eng, &format!("CREATE TYPE toolong AS ENUM ('{long}')"));
    assert_eq!(e.code, "42602");
}

#[test]
fn v250_add_value_sortorder_algorithm_planets() {
    // The planets sequence from expected/enum.out pins the float4
    // midpoint algorithm exactly.
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TYPE planets AS ENUM ('venus','earth','mars')",
    );
    ok(&mut eng, "ALTER TYPE planets ADD VALUE 'uranus'");
    ok(
        &mut eng,
        "ALTER TYPE planets ADD VALUE 'mercury' BEFORE 'venus'",
    );
    ok(
        &mut eng,
        "ALTER TYPE planets ADD VALUE 'saturn' BEFORE 'uranus'",
    );
    ok(
        &mut eng,
        "ALTER TYPE planets ADD VALUE 'jupiter' AFTER 'mars'",
    );
    ok(
        &mut eng,
        "ALTER TYPE planets ADD VALUE 'neptune' AFTER 'uranus'",
    );
    let rows = match run(
        &mut eng,
        "SELECT enumlabel, enumsortorder FROM pg_enum WHERE enumtypid = 'planets'::regtype ORDER BY enumsortorder",
    ) {
        Ok(ExecResult::Select { rows, .. }) => rows
            .iter()
            .map(|r| {
                format!(
                    "{}={}",
                    r[0].to_text().unwrap_or_default(),
                    r[1].to_text().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        rows,
        vec![
            "mercury=0",
            "venus=1",
            "earth=2",
            "mars=3",
            "jupiter=3.25",
            "saturn=3.5",
            "uranus=4",
            "neptune=5"
        ]
    );
}

#[test]
fn v250_add_value_errors_and_if_not_exists() {
    let mut eng = engine();
    rainbow(&mut eng);
    let e = err(&mut eng, "ALTER TYPE rainbow ADD VALUE 'red'");
    assert_eq!(e.code, "42710");
    assert!(
        e.message.contains("enum label \"red\" already exists"),
        "{}",
        e.message
    );
    // IF NOT EXISTS is a no-op, not an error.
    ok(&mut eng, "ALTER TYPE rainbow ADD VALUE IF NOT EXISTS 'red'");
    // Unknown BEFORE/AFTER neighbor: 22023 per typecmds.c.
    let e = err(
        &mut eng,
        "ALTER TYPE rainbow ADD VALUE 'pink' BEFORE 'nonesuch'",
    );
    assert_eq!(e.code, "22023");
    assert!(
        e.message
            .contains("\"nonesuch\" is not an existing enum label"),
        "{}",
        e.message
    );
    // ADD VALUE on a non-enum type: 42809.
    ok(&mut eng, "CREATE TYPE plain AS (a int)");
    let e = err(&mut eng, "ALTER TYPE plain ADD VALUE 'x'");
    assert_eq!(e.code, "42809");
}

#[test]
fn v250_cast_validation_and_text_identity() {
    let mut eng = engine();
    rainbow(&mut eng);
    assert_eq!(one(&mut eng, "SELECT 'red'::rainbow"), "red");
    assert_eq!(one(&mut eng, "SELECT 'red'::rainbow::text"), "red");
    let e = err(&mut eng, "SELECT 'pink'::rainbow");
    assert_eq!(e.code, "22P02");
    assert_eq!(e.message, "invalid input value for enum rainbow: \"pink\"");
    // Row writes validate too.
    ok(&mut eng, "CREATE TABLE et (col rainbow)");
    ok(&mut eng, "INSERT INTO et VALUES ('red')");
    let e = err(&mut eng, "INSERT INTO et VALUES ('pink')");
    assert_eq!(e.code, "22P02");
}

#[test]
fn v250_comparisons_order_by_label_position() {
    let mut eng = engine();
    rainbow(&mut eng);
    assert_eq!(
        one(&mut eng, "SELECT 'orange'::rainbow > 'red'::rainbow"),
        "t"
    );
    assert_eq!(
        one(&mut eng, "SELECT 'blue'::rainbow < 'green'::rainbow"),
        "f"
    );
    ok(&mut eng, "CREATE TABLE et (col rainbow)");
    ok(
        &mut eng,
        "INSERT INTO et VALUES ('purple'),('red'),('green'),('yellow')",
    );
    // Untyped literals coerce against the column's enum type.
    assert_eq!(
        col0(&mut eng, "SELECT col FROM et WHERE col > 'yellow'"),
        vec!["purple", "green"]
    );
    assert_eq!(
        col0(&mut eng, "SELECT col FROM et ORDER BY col"),
        vec!["red", "yellow", "green", "purple"]
    );
    assert_eq!(
        col0(&mut eng, "SELECT col FROM et ORDER BY col DESC"),
        vec!["purple", "green", "yellow", "red"]
    );
    assert_eq!(one(&mut eng, "SELECT min(col) FROM et"), "red");
    assert_eq!(one(&mut eng, "SELECT max(col) FROM et"), "purple");
    // Cross-enum comparison does not exist (42883).
    ok(&mut eng, "CREATE TYPE other AS ENUM ('red','green')");
    let e = err(&mut eng, "SELECT 'red'::rainbow = 'red'::other");
    assert_eq!(e.code, "42883");
}

#[test]
fn v250_enum_first_last_range() {
    let mut eng = engine();
    rainbow(&mut eng);
    assert_eq!(one(&mut eng, "SELECT enum_first(NULL::rainbow)"), "red");
    assert_eq!(one(&mut eng, "SELECT enum_last(NULL::rainbow)"), "purple");
    assert_eq!(
        one(&mut eng, "SELECT enum_range(NULL::rainbow)"),
        "{red,orange,yellow,green,blue,purple}"
    );
    assert_eq!(
        one(
            &mut eng,
            "SELECT enum_range('orange'::rainbow, 'green'::rainbow)"
        ),
        "{orange,yellow,green}"
    );
    assert_eq!(
        one(&mut eng, "SELECT enum_range(NULL, 'yellow'::rainbow)"),
        "{red,orange,yellow}"
    );
    assert_eq!(
        one(&mut eng, "SELECT enum_range('green'::rainbow, NULL)"),
        "{green,blue,purple}"
    );
}

#[test]
fn v250_enum_arrays() {
    let mut eng = engine();
    rainbow(&mut eng);
    assert_eq!(
        one(&mut eng, "SELECT '{red,green,blue}'::rainbow[]"),
        "{red,green,blue}"
    );
    assert_eq!(
        one(&mut eng, "SELECT ('{red,green,blue}'::rainbow[])[2]"),
        "green"
    );
    let e = err(&mut eng, "SELECT '{red,pink}'::rainbow[]");
    assert_eq!(e.code, "22P02");
    ok(&mut eng, "CREATE TABLE et (col rainbow)");
    ok(&mut eng, "INSERT INTO et VALUES ('red'),('blue')");
    assert_eq!(
        col0(
            &mut eng,
            "SELECT col FROM et WHERE col = ANY ('{red,green}'::rainbow[])"
        ),
        vec!["red"]
    );
}

#[test]
fn v250_domain_over_enum() {
    let mut eng = engine();
    rainbow(&mut eng);
    ok(
        &mut eng,
        "CREATE DOMAIN rgb AS rainbow CHECK (VALUE IN ('red','green','blue'))",
    );
    assert_eq!(one(&mut eng, "SELECT 'red'::rgb"), "red");
    // 'purple' is a valid label that fails the domain CHECK.
    let e = err(&mut eng, "SELECT 'purple'::rgb");
    assert_eq!(e.code, "23514");
    // 'pink' is not a label at all: enum input error wins.
    let e = err(&mut eng, "SELECT 'pink'::rgb");
    assert_eq!(e.code, "22P02");
}

#[test]
fn v250_fk_over_enum_columns() {
    let mut eng = engine();
    rainbow(&mut eng);
    ok(&mut eng, "CREATE TABLE p (id rainbow PRIMARY KEY)");
    ok(&mut eng, "CREATE TABLE c (parent rainbow REFERENCES p)");
    ok(&mut eng, "INSERT INTO p VALUES ('red')");
    ok(&mut eng, "INSERT INTO c VALUES ('red')");
    let e = err(&mut eng, "INSERT INTO c VALUES ('blue')");
    assert_eq!(e.code, "23503");
    // Cross-enum FK is rejected at CREATE TABLE.
    ok(&mut eng, "CREATE TYPE bogus AS ENUM ('red')");
    assert!(run(&mut eng, "CREATE TABLE x (parent bogus REFERENCES p)").is_err());
}

#[test]
fn v250_anyenum_function_resolution() {
    let mut eng = engine();
    rainbow(&mut eng);
    ok(
        &mut eng,
        "CREATE FUNCTION echo_me(anyenum) RETURNS text AS $$ BEGIN RETURN $1::text || 'omg'; END $$ LANGUAGE plpgsql",
    );
    assert_eq!(one(&mut eng, "SELECT echo_me('red'::rainbow)"), "redomg");
    // The concrete overload beats the anyenum one.
    ok(
        &mut eng,
        "CREATE FUNCTION echo_me(rainbow) RETURNS text AS $$ BEGIN RETURN $1::text || 'wtf'; END $$ LANGUAGE plpgsql",
    );
    assert_eq!(one(&mut eng, "SELECT echo_me('red'::rainbow)"), "redwtf");
    // After dropping the generic one, an unqualified literal resolves.
    ok(&mut eng, "DROP FUNCTION echo_me(anyenum)");
    assert_eq!(one(&mut eng, "SELECT echo_me('red')"), "redwtf");
}

#[test]
fn v250_rename_value_and_rename_type() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TYPE mood AS ENUM ('sad','ok')");
    ok(&mut eng, "ALTER TYPE mood RENAME VALUE 'ok' TO 'good'");
    assert_eq!(one(&mut eng, "SELECT 'good'::mood"), "good");
    let e = err(&mut eng, "SELECT 'ok'::mood");
    assert_eq!(e.code, "22P02");
    let e = err(&mut eng, "ALTER TYPE mood RENAME VALUE 'nope' TO 'x'");
    assert_eq!(e.code, "22023");
    let e = err(&mut eng, "ALTER TYPE mood RENAME VALUE 'sad' TO 'good'");
    assert_eq!(e.code, "42710");
    // RENAME TO moves the registry entry.
    ok(&mut eng, "ALTER TYPE mood RENAME TO feeling");
    assert_eq!(one(&mut eng, "SELECT 'good'::feeling"), "good");
    assert_eq!(
        one(
            &mut eng,
            "SELECT count(*) FROM pg_type WHERE typname = 'feeling'"
        ),
        "1"
    );
}

#[test]
fn v250_transactional_safety_of_new_values() {
    let mut eng = engine();
    // Type created and committed under xid 9.
    ok(&mut eng, "CREATE TYPE bogus AS ENUM ('good','bad','ugly')");
    // A different transaction (xid 10) adds a value: using it before
    // commit is 55P03, for casts and for enum_last; enum_first does
    // not touch the new value and stays legal.
    ok_x(&mut eng, "ALTER TYPE bogus ADD VALUE 'new'", 10);
    let e = err_x(&mut eng, "SELECT 'new'::bogus", 10);
    assert_eq!(e.code, "55P03");
    assert!(
        e.message.contains("unsafe use of new value \"new\""),
        "{}",
        e.message
    );
    let e = err_x(&mut eng, "SELECT enum_last(NULL::bogus)", 10);
    assert_eq!(e.code, "55P03");
    assert_eq!(one(&mut eng, "SELECT enum_first(NULL::bogus)"), "good");
    // But a type created in the SAME transaction is fully usable
    // (the pg_upgrade rule in check_safe_enum_use).
    ok_x(&mut eng, "CREATE TYPE fresh AS ENUM ('a')", 11);
    ok_x(&mut eng, "ALTER TYPE fresh ADD VALUE 'b'", 11);
    match run_x(&mut eng, "SELECT 'b'::fresh", 11) {
        Ok(ExecResult::Select { rows, .. }) => {
            assert_eq!(rows[0][0].to_text().unwrap_or_default(), "b")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn v250_pg_input_validation_for_enums() {
    let mut eng = engine();
    rainbow(&mut eng);
    assert_eq!(
        one(&mut eng, "SELECT pg_input_is_valid('red', 'rainbow')"),
        "t"
    );
    assert_eq!(
        one(&mut eng, "SELECT pg_input_is_valid('pink', 'rainbow')"),
        "f"
    );
}

#[test]
fn v250_partition_bounds_composite_and_enum() {
    let mut eng = engine();
    // Composite key: the '(1,1)' bound literal must coerce to the
    // record type instead of failing 42804.
    ok(&mut eng, "CREATE TYPE pp_rectype AS (a int, b int)");
    ok(
        &mut eng,
        "CREATE TABLE pp_recpart (a pp_rectype) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE pp_recpart_11 PARTITION OF pp_recpart FOR VALUES IN ('(1,1)')",
    );
    ok(
        &mut eng,
        "CREATE TABLE pp_recpart_23 PARTITION OF pp_recpart FOR VALUES IN ('(2,3)')",
    );
    // NB: actually INSERTing a composite row is a pre-existing
    // engine-wide gap (the INSERT coercion path rejects record
    // values for plain composite tables too) — outside the v2.50
    // scope, which pins only the bound-coercion path exercised
    // above; partition_prune itself never inserts into pp_recpart.
    // Enum key partitions.
    ok(
        &mut eng,
        "CREATE TYPE pp_colors AS ENUM ('green','blue','black')",
    );
    ok(
        &mut eng,
        "CREATE TABLE pp_enumpart (a pp_colors) PARTITION BY LIST (a)",
    );
    ok(
        &mut eng,
        "CREATE TABLE pp_enumpart_green PARTITION OF pp_enumpart FOR VALUES IN ('green')",
    );
    ok(&mut eng, "INSERT INTO pp_enumpart VALUES ('green')");
    assert_eq!(one(&mut eng, "SELECT count(*) FROM pp_enumpart_green"), "1");
    // A label with no partition is an error, not a silent drop.
    assert!(run(&mut eng, "INSERT INTO pp_enumpart VALUES ('black')").is_err());
    // An invalid label in a bound fails at CREATE time.
    assert!(
        run(
            &mut eng,
            "CREATE TABLE pp_enumpart_bad PARTITION OF pp_enumpart FOR VALUES IN ('pink')"
        )
        .is_err()
    );
}

fn run_role(eng: &mut Engine, role: &str, sql: &str) -> Result<ExecResult, ExecError> {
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

#[test]
fn v250_ri_initial_check_function_privs() {
    // PG19 foreign_key.sql ACL section (ri_triggers.c RI_Initial_Check
    // punts to per-row checks as the PK owner when RLS is enabled on
    // the referenced table): the equality operator's function and the
    // implicit cast function are EXECUTE-checked AS THE PK OWNER.
    let mut eng = engine();
    ok(&mut eng, "CREATE ROLE regress_ri_pkowner");
    ok(&mut eng, "CREATE ROLE regress_ri_fkowner");
    ok(
        &mut eng,
        "CREATE FUNCTION regress_ri_int4eq(int4, int4) RETURNS bool AS 'int4eq' LANGUAGE internal IMMUTABLE STRICT",
    );
    ok(
        &mut eng,
        "CREATE OPERATOR === (LEFTARG = int4, RIGHTARG = int4, FUNCTION = regress_ri_int4eq, COMMUTATOR = ===, RESTRICT = eqsel, JOIN = eqjoinsel)",
    );
    ok(
        &mut eng,
        "CREATE OPERATOR CLASS regress_ri_int4_ops FOR TYPE int4 USING btree AS OPERATOR 1 <, OPERATOR 2 <=, OPERATOR 3 ===, OPERATOR 4 >=, OPERATOR 5 >, FUNCTION 1 btint4cmp(int4, int4)",
    );
    ok(
        &mut eng,
        "REVOKE EXECUTE ON FUNCTION regress_ri_int4eq(int4, int4) FROM PUBLIC",
    );
    ok(
        &mut eng,
        "GRANT EXECUTE ON FUNCTION regress_ri_int4eq(int4, int4) TO regress_ri_fkowner",
    );
    ok(&mut eng, "CREATE TYPE fkenum AS ENUM ('one')");
    ok(
        &mut eng,
        "CREATE FUNCTION fkenum_to_int4(fkenum) RETURNS int4 AS 'SELECT 1' LANGUAGE sql IMMUTABLE STRICT",
    );
    ok(
        &mut eng,
        "CREATE CAST (fkenum AS int4) WITH FUNCTION fkenum_to_int4(fkenum) AS IMPLICIT",
    );
    ok(
        &mut eng,
        "REVOKE EXECUTE ON FUNCTION fkenum_to_int4(fkenum) FROM PUBLIC",
    );
    ok(
        &mut eng,
        "GRANT EXECUTE ON FUNCTION fkenum_to_int4(fkenum) TO regress_ri_fkowner",
    );
    ok(&mut eng, "CREATE TABLE pktable_acl_op (a int4)");
    ok(
        &mut eng,
        "CREATE UNIQUE INDEX ON pktable_acl_op (a regress_ri_int4_ops)",
    );
    ok(
        &mut eng,
        "CREATE TABLE pktable_acl_cast (a int4 PRIMARY KEY)",
    );
    ok(&mut eng, "INSERT INTO pktable_acl_op VALUES (1)");
    ok(&mut eng, "INSERT INTO pktable_acl_cast VALUES (1)");
    ok(
        &mut eng,
        "ALTER TABLE pktable_acl_op OWNER TO regress_ri_pkowner",
    );
    ok(
        &mut eng,
        "ALTER TABLE pktable_acl_cast OWNER TO regress_ri_pkowner",
    );
    ok(
        &mut eng,
        "ALTER TABLE pktable_acl_op ENABLE ROW LEVEL SECURITY",
    );
    ok(
        &mut eng,
        "ALTER TABLE pktable_acl_cast ENABLE ROW LEVEL SECURITY",
    );
    ok(
        &mut eng,
        "GRANT REFERENCES ON pktable_acl_op, pktable_acl_cast TO regress_ri_fkowner",
    );
    ok(&mut eng, "CREATE TABLE fktable_acl_op (a int4)");
    ok(&mut eng, "CREATE TABLE fktable_acl_cast (a fkenum)");
    ok(&mut eng, "INSERT INTO fktable_acl_op VALUES (1)");
    ok(&mut eng, "INSERT INTO fktable_acl_cast VALUES ('one')");
    ok(
        &mut eng,
        "ALTER TABLE fktable_acl_op OWNER TO regress_ri_fkowner",
    );
    ok(
        &mut eng,
        "ALTER TABLE fktable_acl_cast OWNER TO regress_ri_fkowner",
    );
    // The FK owner holds EXECUTE on both functions; the PK owner does
    // not, and it is the PK owner whose privileges apply.
    let e = run_role(
        &mut eng,
        "regress_ri_fkowner",
        "ALTER TABLE fktable_acl_op ADD FOREIGN KEY (a) REFERENCES pktable_acl_op (a)",
    )
    .unwrap_err();
    assert_eq!(e.code, "42501");
    assert_eq!(
        e.message,
        "permission denied for function regress_ri_int4eq"
    );
    let e = run_role(
        &mut eng,
        "regress_ri_fkowner",
        "ALTER TABLE fktable_acl_cast ADD FOREIGN KEY (a) REFERENCES pktable_acl_cast (a)",
    )
    .unwrap_err();
    assert_eq!(e.code, "42501");
    assert_eq!(e.message, "permission denied for function fkenum_to_int4");
    // Granting EXECUTE to the PK owner (not the FK owner, who already
    // had it) unblocks both ADDs.
    ok(
        &mut eng,
        "GRANT EXECUTE ON FUNCTION regress_ri_int4eq(int4, int4) TO regress_ri_pkowner",
    );
    ok(
        &mut eng,
        "GRANT EXECUTE ON FUNCTION fkenum_to_int4(fkenum) TO regress_ri_pkowner",
    );
    run_role(
        &mut eng,
        "regress_ri_fkowner",
        "ALTER TABLE fktable_acl_op ADD FOREIGN KEY (a) REFERENCES pktable_acl_op (a)",
    )
    .unwrap();
    // The cast arm's positive control uses an empty FK table: the
    // row-level cross-type key comparison does not apply cast
    // functions in this engine (a pre-existing gap, unrelated to
    // the privilege rule pinned here).
    ok(&mut eng, "DELETE FROM fktable_acl_cast");
    run_role(
        &mut eng,
        "regress_ri_fkowner",
        "ALTER TABLE fktable_acl_cast ADD FOREIGN KEY (a) REFERENCES pktable_acl_cast (a)",
    )
    .unwrap();
}

#[test]
fn v250_json_object_key_implicit_json_cast() {
    // PG19 sqljson.sql mood regression (jsonfuncs.c
    // datum_to_jsonb_internal): a JSON_OBJECT key whose type reaches
    // json through an implicit cast is JSONTYPE_CAST — 22023, not a
    // scalar key. Without the cast, a plain enum key is fine.
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TYPE mood AS ENUM ('happy', 'sad', 'neutral')",
    );
    // Plain enum key, no cast to json anywhere: succeeds.
    assert_eq!(
        one(&mut eng, "SELECT JSON_OBJECT('happy'::mood: '123'::jsonb)"),
        "{\"happy\": 123}"
    );
    ok(
        &mut eng,
        "CREATE FUNCTION mood_to_json(mood) RETURNS json AS $$ SELECT to_json($1::text); $$ LANGUAGE sql IMMUTABLE",
    );
    ok(
        &mut eng,
        "CREATE CAST (mood AS json) WITH FUNCTION mood_to_json(mood) AS IMPLICIT",
    );
    let e = err(&mut eng, "SELECT JSON_OBJECT('happy'::mood: '123'::jsonb)");
    assert_eq!(e.code, "22023");
    assert_eq!(
        e.message,
        "key value must be scalar, not array, composite, or json"
    );
    // Text keys are unaffected by the mood cast.
    assert_eq!(
        one(&mut eng, "SELECT JSON_OBJECT('happy'::text: '123'::jsonb)"),
        "{\"happy\": 123}"
    );
    // Dropping the cast makes the enum key a plain scalar again.
    ok(&mut eng, "DROP CAST (mood AS json)");
    assert_eq!(
        one(&mut eng, "SELECT JSON_OBJECT('happy'::mood: '123'::jsonb)"),
        "{\"happy\": 123}"
    );
}
