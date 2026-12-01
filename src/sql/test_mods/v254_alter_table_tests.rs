use super::*;

// v2.54 (ALTER_TABLE milestone): parser-level tests for the new
// surface — ALTER FUNCTION strictness, optional AS in CREATE
// DOMAIN, ALTER TABLE NOT OF, SET SCHEMA on domains/types,
// DROP DOMAIN CASCADE recording, and the ENFORCED-duplication
// error. Exec-level behavior is covered by the alter_table
// conformance solo.

fn parse(sql: &str) -> Stmt {
    parse_statement(sql).expect("parses")
}

#[test]
fn alter_function_strict_parses() {
    match parse("ALTER FUNCTION f(int) STRICT;") {
        Stmt::AlterFunction { strict, .. } => assert_eq!(strict, Some(true)),
        other => panic!("expected AlterFunction, got {:?}", other),
    }
    match parse("ALTER FUNCTION f(int) RETURNS NULL ON NULL INPUT;") {
        Stmt::AlterFunction { strict, .. } => assert_eq!(strict, Some(true)),
        other => panic!("expected AlterFunction, got {:?}", other),
    }
    match parse("ALTER FUNCTION f(int) CALLED ON NULL INPUT;") {
        Stmt::AlterFunction { strict, .. } => assert_eq!(strict, Some(false)),
        other => panic!("expected AlterFunction, got {:?}", other),
    }
    // Volatility actions leave strict untouched.
    match parse("ALTER FUNCTION f(int) IMMUTABLE;") {
        Stmt::AlterFunction {
            strict, volatility, ..
        } => {
            assert_eq!(strict, None);
            assert_eq!(volatility, FuncVolatility::Immutable);
        }
        other => panic!("expected AlterFunction, got {:?}", other),
    }
}

#[test]
fn create_domain_as_is_optional() {
    match parse("CREATE DOMAIN d1 integer CHECK (value > 0);") {
        Stmt::CreateDomain { name, .. } => assert_eq!(name, "d1"),
        other => panic!("expected CreateDomain, got {:?}", other),
    }
    match parse("CREATE DOMAIN d2 AS integer;") {
        Stmt::CreateDomain { name, .. } => assert_eq!(name, "d2"),
        other => panic!("expected CreateDomain, got {:?}", other),
    }
    // Schema-qualified domain name.
    match parse("CREATE DOMAIN alter1.posint integer;") {
        Stmt::CreateDomain { name, .. } => assert_eq!(name, "alter1.posint"),
        other => panic!("expected CreateDomain, got {:?}", other),
    }
}

#[test]
fn alter_table_not_of_parses() {
    match parse("ALTER TABLE tt7 NOT OF;") {
        Stmt::AlterTable { actions, .. } => {
            assert!(matches!(actions[0], AlterAction::NotOfType));
        }
        other => panic!("expected AlterTable, got {:?}", other),
    }
}

#[test]
fn alter_domain_set_schema_parses() {
    match parse("ALTER DOMAIN alter1.posint SET SCHEMA alter2;") {
        Stmt::AlterDomain { name, action } => {
            assert_eq!(name, "alter1.posint");
            assert!(matches!(
                action,
                AlterDomainAction::SetSchema { schema } if schema == "alter2"
            ));
        }
        other => panic!("expected AlterDomain, got {:?}", other),
    }
}

#[test]
fn alter_type_set_schema_parses() {
    match parse("ALTER TYPE alter1.ctype SET SCHEMA alter2;") {
        Stmt::AlterType { actions, .. } => {
            assert!(matches!(
                actions[0],
                AlterTypeAction::SetSchema { ref schema } if schema == "alter2"
            ));
        }
        other => panic!("expected AlterType, got {:?}", other),
    }
}

#[test]
fn drop_domain_cascade_recorded() {
    match parse("DROP DOMAIN d CASCADE;") {
        Stmt::DropDomain { cascade, .. } => assert!(cascade),
        other => panic!("expected DropDomain, got {:?}", other),
    }
    match parse("DROP DOMAIN d RESTRICT;") {
        Stmt::DropDomain { cascade, .. } => assert!(!cascade),
        other => panic!("expected DropDomain, got {:?}", other),
    }
    match parse("DROP DOMAIN d;") {
        Stmt::DropDomain { cascade, .. } => assert!(!cascade),
        other => panic!("expected DropDomain, got {:?}", other),
    }
}

#[test]
fn duplicate_enforced_clause_is_42601() {
    let err = parse_statement(
        "ALTER TABLE renamecolumn ADD COLUMN y int CHECK (x > 0) NOT ENFORCED ENFORCED;",
    )
    .expect_err("duplicate ENFORCED must fail");
    assert_eq!(err.code, "42601");
    assert!(
        err.message.contains("multiple ENFORCED/NOT ENFORCED"),
        "message: {}",
        err.message
    );
    // A single clause is fine.
    parse("ALTER TABLE renamecolumn ADD COLUMN y int CHECK (x > 0) NOT ENFORCED;");
}

#[test]
fn cidr_parse_and_mask() {
    // v2.54 fix round: PG19 cidr_in REJECTS host bits set to the
    // right of the mask (network.c: "Value has bits set to right of
    // mask") — it does not mask them; cidr_out always shows the
    // prefix length.
    assert_eq!(
        crate::exec::parse_cidr("192.168.1.0/24").unwrap(),
        "192.168.1.0/24"
    );
    assert_eq!(crate::exec::parse_cidr("10.0.0.0").unwrap(), "10.0.0.0/32");
    assert!(crate::exec::parse_cidr("192.168.1.5/24").is_err());
    assert!(crate::exec::parse_cidr("192.168.1.2/30").is_err());
    assert!(crate::exec::parse_cidr("ffff:ffff:ffff:ffff::/24").is_err());
    assert_eq!(
        crate::exec::parse_cidr("ffff:ff00::/24").unwrap(),
        "ffff:ff00::/24"
    );
    assert!(crate::exec::parse_cidr("10.0.0.0/33").is_err());
    assert!(crate::exec::parse_cidr("nonsense").is_err());
}
