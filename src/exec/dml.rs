// v1.78 mechanical split: moved verbatim from src/exec.rs (4478-9073).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

pub(crate) fn assign_err(col_name: &str, col_type: &ColType, from: &str) -> ExecError {
    exec_err(
        "42804",
        format!(
            "column \"{}\" is of type {} but expression is of type {}",
            col_name,
            // v0.35: show the typmod for character columns.
            col_type.typmod_display(),
            from
        ),
    )
}

/// Coerce an INSERT literal to the target column type. SQL literals
/// start life as Postgres' "unknown" type, so int/float/text literals
/// coerce generously (with range checks); typed literals (DATE '...'
/// etc.) and anything else go through the strict value path.
pub(crate) fn coerce_literal(
    lit: &Literal,
    col_type: &ColType,
    col_name: &str,
) -> Result<Value, ExecError> {
    match lit {
        Literal::Null => Ok(Value::Null),
        Literal::SmallInt(i) => coerce_int_lit(*i as i128, col_type, col_name, lit.type_name()),
        Literal::Int(i) => coerce_int_lit(*i as i128, col_type, col_name, lit.type_name()),
        Literal::BigInt(i) => coerce_int_lit(*i as i128, col_type, col_name, lit.type_name()),
        Literal::Real(f) => coerce_float_lit(*f as f64, col_type, col_name, lit.type_name()),
        Literal::Float(f) => coerce_float_lit(*f, col_type, col_name, lit.type_name()),
        Literal::Numeric(n) => coerce_numeric_lit(n, col_type, col_name),
        // Decimal literal text: parse exactly for numeric targets so
        // high-precision decimals don't round-trip through f64.
        Literal::Decimal(s) => match col_type {
            // v0.60: a numeric(p,s) target applies PG19's typmod
            // (round to scale, overflow check).
            ColType::Numeric(tm) => crate::storage::Numeric::parse(s)
                .map_err(|_| {
                    exec_err(
                        "22P02",
                        format!("invalid input syntax for type numeric: {:?}", s),
                    )
                })
                .and_then(|n| apply_numeric_typmod(n, *tm))
                .map(Value::Numeric),
            ColType::Float4 => s
                .parse::<f64>()
                .map(|f| Value::Float4(f as f32))
                .map_err(|_| assign_err(col_name, col_type, lit.type_name())),
            ColType::Float => s
                .parse::<f64>()
                .map(Value::Float)
                .map_err(|_| assign_err(col_name, col_type, lit.type_name())),
            // v2.25: decimal literal -> integer column: parse exactly
            // as numeric, then the numeric->int assignment cast.
            ColType::SmallInt | ColType::Int | ColType::BigInt => {
                let n = crate::storage::Numeric::parse(s).map_err(|_| {
                    exec_err(
                        "22P02",
                        format!("invalid input syntax for type numeric: {:?}", s),
                    )
                })?;
                coerce_value(Value::Numeric(n), col_type, col_name)
            }
            ColType::Text => Ok(Value::text(s.as_str())),
            _ => Err(assign_err(col_name, col_type, lit.type_name())),
        },
        // Unknown-type text literal: through the type's input function
        // (so INSERT INTO d VALUES ('2026-01-01') works for dates).
        // v0.35: character targets use assignment (input-function)
        // semantics: blank-tolerant truncation, 22001 on non-blank excess.
        Literal::Text(s) => {
            let v = Value::text(s.clone());
            let r = match col_type {
                ColType::Char(_) | ColType::Varchar(_) => eval_assign_cast(&v, col_type),
                _ => eval_cast(&v, *col_type),
            };
            r.map_err(|e| {
                if e.code == "42846" {
                    assign_err(col_name, col_type, lit.type_name())
                } else {
                    e
                }
            })
        }
        // Unknown-type boolean literal.
        Literal::Bool(b) => match col_type {
            ColType::Bool => Ok(Value::Bool(*b)),
            ColType::Text => Ok(Value::text(if *b { "true" } else { "false" })),
            _ => Err(assign_err(col_name, col_type, lit.type_name())),
        },
        // Typed literals (DATE '...', BYTEA '...', ...): strict.
        other => coerce_value(other.clone().into_value(), col_type, col_name),
    }
}

/// Integer literal (unknown type) to a column: any int kind with a
/// range check, float/numeric widening, or text rendering.
pub(crate) fn coerce_int_lit(
    i: i128,
    col_type: &ColType,
    col_name: &str,
    _from: &str,
) -> Result<Value, ExecError> {
    let range = |i: i128| {
        coerce_value(
            Value::BigInt(i64::try_from(i).map_err(|_| exec_err("22003", "integer out of range"))?),
            col_type,
            col_name,
        )
    };
    match col_type {
        ColType::SmallInt => i16::try_from(i)
            .map(Value::SmallInt)
            .map_err(|_| exec_err("22003", "smallint out of range")),
        ColType::Int => i32::try_from(i)
            .map(|w| Value::Int(w as i64))
            .map_err(|_| exec_err("22003", "integer out of range")),
        ColType::BigInt => i64::try_from(i)
            .map(Value::BigInt)
            .map_err(|_| exec_err("22003", "bigint out of range")),
        ColType::Text => Ok(Value::text(i.to_string())),
        _ => range(i),
    }
}

/// Float literal (unknown type) to a column.
pub(crate) fn coerce_float_lit(
    f: f64,
    col_type: &ColType,
    col_name: &str,
    from: &str,
) -> Result<Value, ExecError> {
    match col_type {
        ColType::Float4 => {
            if f.abs() > f32::MAX as f64 {
                return Err(exec_err("22003", "value out of range for type real"));
            }
            Ok(Value::Float4(f as f32))
        }
        ColType::Float => Ok(Value::Float(f)),
        ColType::Numeric(tm) => Numeric::from_f64(f)
            .map_err(|_| exec_err("22003", "value out of range for type numeric"))
            .and_then(|n| apply_numeric_typmod(n, *tm))
            .map(Value::Numeric),
        // v2.25: float literal -> integer column is PG's assignment
        // cast (rint + range check), not a type mismatch.
        ColType::SmallInt | ColType::Int | ColType::BigInt => float_to_int_value(f, col_type),
        ColType::Text => Ok(Value::text(Value::Float(f).to_text().unwrap_or_default())),
        _ => Err(assign_err(col_name, col_type, from)),
    }
}

/// v0.60: PG19 `apply_typmod` for assignment to `numeric(p,s)`
/// (src/backend/utils/adt/numeric.c): round to the declared scale,
/// then error 22003 ("numeric field overflow") when the value needs
/// more than precision - scale digits left of the decimal point.
pub(crate) fn apply_numeric_typmod(
    n: Numeric,
    tm: Option<(u32, i32)>,
) -> Result<Numeric, ExecError> {
    let (p, s) = match tm {
        None => return Ok(n),
        Some(t) => t,
    };
    n.apply_typmod(p, s).map_err(|e| {
        let detail = match e {
            crate::storage::TypmodError::Infinite => format!(
                "a field with precision {}, scale {} cannot hold an infinite value",
                p, s
            ),
            crate::storage::TypmodError::Overflow => {
                let bound = if (p as i64) - (s as i64) > 0 {
                    format!("10^{}", (p as i64) - (s as i64))
                } else {
                    "1".to_string()
                };
                format!(
                    "a field with precision {}, scale {} must round to an absolute value less than {}",
                    p, s, bound
                )
            }
        };
        exec_err("22003", format!("numeric field overflow: {}", detail))
    })
}

/// Numeric literal (unknown type, only via params) to a column.
pub(crate) fn coerce_numeric_lit(
    n: &Numeric,
    col_type: &ColType,
    col_name: &str,
) -> Result<Value, ExecError> {
    match col_type {
        ColType::Numeric(tm) => apply_numeric_typmod(n.clone(), *tm).map(Value::Numeric),
        ColType::Float4 => Ok(Value::Float4(n.to_f64() as f32)),
        ColType::Float => Ok(Value::Float(n.to_f64())),
        // v2.25: numeric literal -> integer column is PG's assignment
        // cast (round half away from zero + range check).
        ColType::SmallInt | ColType::Int | ColType::BigInt => {
            coerce_value(Value::Numeric(n.clone()), col_type, col_name)
        }
        ColType::Text => Ok(Value::text(n.to_text())),
        _ => Err(assign_err(col_name, col_type, "numeric")),
    }
}

/// v2.25: PG19's float->integer assignment cast (float.c dtoi2/4/8,
/// ftoi2/4/8): rint() (round half to even), then a range check that
/// NaN also fails — 22003 "<type> out of range".
fn float_to_int_value(f: f64, col_type: &ColType) -> Result<Value, ExecError> {
    let range_msg = match col_type {
        ColType::SmallInt => "smallint out of range",
        ColType::Int => "integer out of range",
        _ => "bigint out of range",
    };
    let r = f.round_ties_even();
    if r.is_nan() {
        return Err(exec_err("22003", range_msg.to_string()));
    }
    match col_type {
        ColType::SmallInt => {
            if r < i16::MIN as f64 || r > i16::MAX as f64 {
                Err(exec_err("22003", range_msg.to_string()))
            } else {
                Ok(Value::SmallInt(r as i16))
            }
        }
        ColType::Int => {
            if r < i32::MIN as f64 || r > i32::MAX as f64 {
                Err(exec_err("22003", range_msg.to_string()))
            } else {
                Ok(Value::Int(r as i64))
            }
        }
        _ => {
            // float.c FLOAT8_FITS_IN_INT64 bounds.
            if r < -9_223_372_036_854_775_808.0 || r >= 9_223_372_036_854_776_000.0 {
                Err(exec_err("22003", range_msg.to_string()))
            } else {
                Ok(Value::BigInt(r as i64))
            }
        }
    }
}

/// Coerce an evaluated UPDATE value to the target column type: same
/// type, numeric widening, or text through the type's input function.
/// Narrowing a computed value needs an explicit cast (like Postgres).
pub(crate) fn coerce_value(
    v: Value,
    col_type: &ColType,
    col_name: &str,
) -> Result<Value, ExecError> {
    if v == Value::Null || v.col_type() == *col_type {
        return Ok(v);
    }
    // v0.81: a Record value (from ROW(...) or a named-composite cast)
    // assigns into a Composite column directly — the fields were
    // already coerced at cast time.
    if matches!(v, Value::Record(_)) && matches!(col_type, ColType::Composite) {
        return Ok(v);
    }
    // v2.37: reg* values ride as their text output form (the named
    // casts in eval_expr produce Text for regclass & friends), so a
    // text value assigning to a reg* target is already in target
    // form. Set-op branch coercion hits this (tableoid::regclass
    // UNION branches failed 42804 before).
    if matches!(v, Value::Text(_) | Value::BpChar(_))
        && matches!(
            col_type,
            ColType::Regclass | ColType::Regproc | ColType::Regprocedure | ColType::Regnamespace
        )
    {
        return Ok(v);
    }
    // v2.44: geometric columns carry canonical text; a text input
    // validates + canonicalizes through the type's input function
    // (PG assignment cast via the input function).
    if matches!(
        col_type,
        ColType::Point
            | ColType::BoxGeo
            | ColType::Circle
            | ColType::Polygon
            | ColType::Lseg
            | ColType::PathGeo
            | ColType::Line
    ) {
        return match &v {
            Value::Text(s) | Value::BpChar(s) => {
                super::geometry::geo_input(*col_type, s).map(Value::text)
            }
            _ => Err(exec_err(
                "42804",
                format!(
                    "column \"{}\" is of type {} but expression is of type {}",
                    col_name,
                    col_type.sql_name(),
                    v.col_type().sql_name()
                ),
            )),
        };
    }
    // v0.65: narrowing integer assignments (PG's assignment casts, e.g.
    // nextval()'s bigint into a serial integer column). Overflow is
    // PG19's 22003, not a type mismatch.
    match (&v, col_type) {
        (Value::BigInt(i), ColType::SmallInt) => {
            return i16::try_from(*i)
                .map(Value::SmallInt)
                .map_err(|_| exec_err("22003", "smallint out of range"));
        }
        (Value::BigInt(i), ColType::Int) => {
            return i32::try_from(*i)
                .map(|x| Value::Int(x as i64))
                .map_err(|_| exec_err("22003", "integer out of range"));
        }
        (Value::Int(i), ColType::SmallInt) => {
            return i16::try_from(*i)
                .map(Value::SmallInt)
                .map_err(|_| exec_err("22003", "smallint out of range"));
        }
        _ => {}
    }
    // v2.25: numeric / float -> integer assignment casts (pg_cast.dat:
    // numeric->int2/int4/int8 and float4/float8->int2/int4/int8 are all
    // castcontext 'a'). PG19 numeric_int2/4/8 round half away from zero
    // (Numeric::to_i64's semantics), report 22003 "<type> out of range"
    // on overflow, and 0A000 on NaN/Infinity ("cannot convert NaN to
    // integer", numeric.c). The float casts (float.c dtoi2/4/8,
    // ftoi2/4/8) apply rint() — round half to even — then the same
    // 22003 range check, with NaN failing it.
    match (&v, col_type) {
        (Value::Numeric(n), ColType::SmallInt | ColType::Int | ColType::BigInt) => {
            let (pg_name, range_msg) = match col_type {
                ColType::SmallInt => ("smallint", "smallint out of range"),
                ColType::Int => ("integer", "integer out of range"),
                _ => ("bigint", "bigint out of range"),
            };
            if n.is_nan() {
                return Err(exec_err(
                    "0A000",
                    format!("cannot convert NaN to {}", pg_name),
                ));
            }
            if n.to_f64().is_infinite() {
                return Err(exec_err(
                    "0A000",
                    format!("cannot convert infinity to {}", pg_name),
                ));
            }
            let i = n
                .to_i64()
                .ok_or_else(|| exec_err("22003", range_msg.to_string()))?;
            return match col_type {
                ColType::SmallInt => i16::try_from(i)
                    .map(Value::SmallInt)
                    .map_err(|_| exec_err("22003", range_msg.to_string())),
                ColType::Int => i32::try_from(i)
                    .map(|x| Value::Int(x as i64))
                    .map_err(|_| exec_err("22003", range_msg.to_string())),
                _ => Ok(Value::BigInt(i)),
            };
        }
        (Value::Float(f), ColType::SmallInt | ColType::Int | ColType::BigInt) => {
            return float_to_int_value(*f, col_type);
        }
        (Value::Float4(f), ColType::SmallInt | ColType::Int | ColType::BigInt) => {
            return float_to_int_value(*f as f64, col_type);
        }
        _ => {}
    }
    let widened = match (&v, col_type) {
        (Value::SmallInt(i), ColType::Int) => Some(Value::Int(*i as i64)),
        (Value::SmallInt(i), ColType::BigInt) => Some(Value::BigInt(*i as i64)),
        (Value::SmallInt(i), ColType::Float4) => Some(Value::Float4(*i as f32)),
        (Value::SmallInt(i), ColType::Float) => Some(Value::Float(*i as f64)),
        (Value::SmallInt(i), ColType::Numeric(_)) => {
            Some(Value::Numeric(Numeric::from_i64(*i as i64)))
        }
        (Value::Int(i), ColType::BigInt) => Some(Value::BigInt(*i)),
        // v2.56: int4 -> regclass is an identity assignment cast
        // (the oid rides as Value::Int; regclass rendering happens
        // at output). eval_cast cannot do it (it needs the
        // catalog), which broke tableoid generated columns of
        // regclass type.
        (Value::Int(i), ColType::Regclass) => Some(Value::Int(*i)),
        (Value::BigInt(i), ColType::Regclass) => Some(Value::Int(*i as i64)),
        (Value::Int(i), ColType::Float4) => Some(Value::Float4(*i as f32)),
        (Value::Int(i), ColType::Float) => Some(Value::Float(*i as f64)),
        (Value::Int(i), ColType::Numeric(_)) => Some(Value::Numeric(Numeric::from_i64(*i))),
        (Value::BigInt(i), ColType::Float) => Some(Value::Float(*i as f64)),
        // v2.43: int8 -> float4 is a PG assignment cast (pg_cast.dat
        // castcontext 'a'); the missing arm made INSERT of an integer
        // literal/expr into a real column fail 42804 (v2.42 follow-on).
        (Value::BigInt(i), ColType::Float4) => Some(Value::Float4(*i as f32)),
        // v2.43: float8 -> float4 is likewise an assignment cast.
        (Value::Float(f), ColType::Float4) => Some(Value::Float4(*f as f32)),
        (Value::BigInt(i), ColType::Numeric(_)) => Some(Value::Numeric(Numeric::from_i64(*i))),
        (Value::Float4(f), ColType::Float) => Some(Value::Float(*f as f64)),
        (Value::Float4(f), ColType::Numeric(_)) => Numeric::from_f32(*f).ok().map(Value::Numeric),
        (Value::Float(f), ColType::Numeric(_)) => Numeric::from_f64(*f).ok().map(Value::Numeric),
        // v0.60: assigning a numeric value to numeric(p,s) applies PG19's typmod.
        (Value::Numeric(n), ColType::Numeric(_)) => Some(Value::Numeric(n.clone())),
        (Value::Numeric(n), ColType::Float4) => Some(Value::Float4(n.to_f64() as f32)),
        (Value::Numeric(n), ColType::Float) => Some(Value::Float(n.to_f64())),
        _ => None,
    };
    if let Some(w) = widened {
        // v0.60: assignment to numeric(p,s) applies PG19's typmod
        // (round to scale, then check precision).
        if let (Value::Numeric(n), ColType::Numeric(tm)) = (&w, col_type) {
            return apply_numeric_typmod(n.clone(), *tm).map(Value::Numeric);
        }
        return Ok(w);
    }
    // Text goes through the type's input function (assignment cast).
    // v0.35: character targets use assignment semantics; bpchar values
    // coerce like text.
    // v2.25: PG assignment context also converts ANY source type to a
    // text target through its output function (CoerceViaIO — e.g.
    // INSERT INTO t(textcol) SELECT 1), resolves oid targets (carried
    // as Value::Int here; int4->oid is an assignment cast), and casts
    // within the date/time family (timestamp <-> timestamptz, date ->
    // timestamp(tz), timestamp(tz) -> date are all castcontext 'a').
    // eval_assign_cast / eval_cast implement exactly those
    // conversions; everything else stays a 42804 type mismatch.
    // v2.56: regclass joins the oid family here — int4 -> regclass
    // is a PG assignment cast (a tableoid generated column of
    // regclass type computes into it).
    let io_or_family = matches!(col_type, ColType::Text | ColType::Oid | ColType::Regclass)
        || (matches!(
            v,
            Value::Date(_) | Value::Timestamp(_) | Value::Timestamptz(_)
        ) && matches!(
            col_type,
            ColType::Date | ColType::Timestamp | ColType::Timestamptz
        ))
        // Array -> array assignment retypes element-wise (PG's
        // array assignment cast; eval_cast's Array arm).
        || (matches!(v, Value::Array(_)) && matches!(col_type, ColType::Array(_)));
    if matches!(v, Value::Text(_) | Value::BpChar(_))
        || matches!(col_type, ColType::Char(_) | ColType::Varchar(_))
        || io_or_family
    {
        return eval_assign_cast(&v, col_type).map_err(|e| {
            if e.code == "42846" {
                assign_err(col_name, col_type, &v.type_name())
            } else {
                e
            }
        });
    }
    Err(assign_err(col_name, col_type, &v.type_name()))
}

/// v0.10: materialize a DML statement's WITH list. DML bodies cannot
/// reference the CTEs (except through subqueries in UPDATE's SET/WHERE or
/// the RETURNING list), but the CTEs are still evaluated — like Postgres,
/// which runs them for their side effects and validation.
pub(crate) fn materialize_dml_ctes(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    with: &[CteDef],
) -> Result<Vec<Rc<CteBinding>>, ExecError> {
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng,
        snap: ctx.snap,
        own: ctx.own,
        all_xids: ctx.all_xids.clone(),
        session: ctx.session,
        role: ctx.role,
        read_only: ctx.read_only,
        depth: 0,
        lock_ids: &mut lock_ids,
        ctes: Vec::new(),
        wctx: None,
        srf_vals: Vec::new(),
        grouping_union: None,
        grouping_frame: Vec::new(),
        priv_scopes: Vec::new(),
        priv_role_override: None,
        hashed_exists: Rc::new(RefCell::new(HashMap::new())),
        immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
        hashed_in: Rc::new(RefCell::new(Vec::new())),
        pending_updates: None,
        write: Some(qwrite_from_ctx(
            &mut *ctx.writes,
            ctx.write_xid,
            ctx.level,
            ctx.default_toast_compression,
        )),
    };
    materialize_ctes(&mut q, with, &[])?;
    Ok(q.ctes)
}

/// v0.10: output column names/types for a RETURNING list, resolved
/// against the target table's columns. `qual` is the visible qualifier
/// for column references; it differs from `table` only when DELETE
/// carries an alias (v0.65) or UPDATE carries one (v0.76). `extra` holds
/// the UPDATE ... FROM / DELETE ... USING source schemas (v0.76, PG19:
/// RETURNING may reference those tables); they are flattened ahead of
/// the target schema into a single scope, exactly like the runtime's
/// combined evaluation schemas, so ambiguity (42702) and resolution
/// agree between Describe and execution.
/// v1.22: `describe_returning` now expands `RETURNING *` /
/// `RETURNING qual.*` (PG19) to the target table's columns, in order,
/// and returns the expanded item list alongside the column descriptors
/// so execution projects the same list.
pub(crate) fn describe_returning(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    table: &str,
    qual: &str,
    extra: &[Vec<QCol>],
    returning: &[SelectItem],
    // v2.56: PG19 RETURNING old/new aliases (UPDATE/DELETE only):
    // `old.*` / `new.*` expand to the target's columns qualified
    // by "old"/"new", and old.col / new.col resolve against extra
    // old/new scopes appended to the type schema.
    old_new: bool,
) -> Result<(Vec<(String, ColType)>, Vec<SelectItem>), ExecError> {
    let t = eng
        .db
        .find_table(table, snap, &[own], session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?;
    // v1.22: expand `*` / `qual.*` to explicit column references.
    let mut expanded: Vec<SelectItem> = Vec::with_capacity(returning.len());
    for item in returning {
        match item {
            SelectItem::CompositeStar(_) => {
                // v2.35: expanded at projection time (project_item_values).
                expanded.push(item.clone());
            }
            SelectItem::All => {
                for (n, _) in &t.columns {
                    expanded.push(SelectItem::Expr {
                        expr: Expr::Column {
                            table: Some(qual.to_string()),
                            name: n.clone(),
                        },
                        alias: None,
                    });
                }
                // v2.37: PG19 expands RETURNING * over the whole
                // range table — the target first, then the UPDATE
                // FROM / DELETE USING relations in FROM order
                // (parse_target.c expandRTE over the rtable).
                for s in extra {
                    for c in s.iter().filter(|c| !c.hidden) {
                        expanded.push(SelectItem::Expr {
                            expr: Expr::Column {
                                table: Some(c.qual.clone()),
                                name: c.name.clone(),
                            },
                            alias: None,
                        });
                    }
                }
            }
            SelectItem::AllOf(q) if old_new && (q == "old" || q == "new") => {
                // v2.56: RETURNING old.* / new.* (PG19): the
                // pre-/post-image of the target row, output names
                // are the bare column names.
                for (n, _) in &t.columns {
                    expanded.push(SelectItem::Expr {
                        expr: Expr::Column {
                            table: Some(q.clone()),
                            name: n.clone(),
                        },
                        alias: None,
                    });
                }
            }
            SelectItem::AllOf(q) if q == qual => {
                for (n, _) in &t.columns {
                    expanded.push(SelectItem::Expr {
                        expr: Expr::Column {
                            table: Some(qual.to_string()),
                            name: n.clone(),
                        },
                        alias: None,
                    });
                }
            }
            SelectItem::AllOf(q) => {
                // v2.37: RETURNING src.* over a FROM/USING relation.
                let mut matched = false;
                for s in extra {
                    for c in s.iter().filter(|c| !c.hidden && &c.qual == q) {
                        matched = true;
                        expanded.push(SelectItem::Expr {
                            expr: Expr::Column {
                                table: Some(c.qual.clone()),
                                name: c.name.clone(),
                            },
                            alias: None,
                        });
                    }
                }
                if !matched {
                    return Err(exec_err(
                        "42601",
                        "RETURNING qual.* for a non-target table is not supported",
                    ));
                }
            }
            SelectItem::Expr { .. } => expanded.push(item.clone()),
        }
    }
    let mut combined: Vec<QCol> = Vec::new();
    for s in extra {
        combined.extend(s.iter().cloned());
    }
    combined.extend(t.columns.iter().map(|(n, ty)| QCol {
        qual: qual.to_string(),
        name: n.clone(),
        ty: *ty,

        hidden: false,
        src_ord: 0,
    }));
    // v2.56: append the old/new scopes only when the expanded list
    // actually references them — unqualified references must keep
    // resolving to the target row alone.
    if old_new {
        let uses_old_new = expanded.iter().any(|it| {
            let SelectItem::Expr { expr, .. } = it else {
                return false;
            };
            let mut refs = Vec::new();
            crate::sql::collect_col_refs(expr, &mut refs);
            refs.iter()
                .any(|(q, _)| q.as_deref() == Some("old") || q.as_deref() == Some("new"))
        });
        if uses_old_new {
            for qn in ["old", "new"] {
                combined.extend(t.columns.iter().map(|(n, ty)| QCol {
                    qual: qn.to_string(),
                    name: n.clone(),
                    ty: *ty,
                    hidden: false,
                    src_ord: 0,
                }));
            }
        }
    }
    let schemas: Vec<Vec<QCol>> = vec![combined];
    let refs: Vec<&[QCol]> = schemas.iter().map(|s| s.as_slice()).collect();
    let mut out = Vec::new();
    for item in &expanded {
        if let SelectItem::Expr { expr, alias } = item {
            let ty = expr_type(eng, snap, own, session, &refs, &[], &[], expr)?;
            let name = alias.clone().unwrap_or_else(|| expr_col_name(expr));
            out.push((name, ty));
        }
    }
    Ok((out, expanded))
}

/// v0.10: evaluate a RETURNING list against one affected row.
pub(crate) fn project_returning(
    eng: &mut Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    role: &str,
    scopes: &[(&[QCol], &[Value])],
    // v1.40: per-row provenance for RETURNING system columns (see
    // `eval_dml_expr`). One entry per range in the scope; the
    // FROM/USING range (if any) carries row_id = u64::MAX.
    prov: &[RowProv],
    returning: &[SelectItem],
    ctes: &[Rc<CteBinding>],
    // v1.33: statement write context (see `eval_dml_expr`).
    mut write: Option<QWrite<'_>>,
) -> Result<Vec<Value>, ExecError> {
    let mut out = Vec::with_capacity(returning.len());
    for item in returning {
        if let SelectItem::Expr { expr, .. } = item {
            // v1.33: reborrow the write context per row (it is consumed
            // by the move into `eval_dml_expr`).
            let w = write.as_mut().map(QWrite::reborrow);
            out.push(eval_dml_expr(
                eng,
                snap,
                own,
                session,
                role,
                scopes,
                Some(prov),
                expr,
                ctes,
                None,
                w,
            )?);
        }
    }
    Ok(out)
}

/// v0.10: resolved `ON CONFLICT` arbiter.
pub(crate) struct UpsertPlan {
    /// (index name, key column positions) for every arbitrating unique
    /// index, in deterministic order.
    pub(crate) indexes: Vec<(String, Vec<usize>)>,
    /// Target column positions for DO UPDATE SET, in SET order.
    pub(crate) set_cols: Vec<usize>,
    pub(crate) action: ConflictAction,
    /// v0.71: the constraint behind each arbiter index, for mapping a
    /// partitioned target's arbiter to each leaf's backing index
    /// (`{leaf}_{constraint}`, the v0.70 naming convention). `None`
    /// for standalone unique indexes, which have no per-leaf
    /// enforcement in this engine.
    pub(crate) con_names: Vec<Option<String>>,
    /// v0.71: key column NAMES for each arbiter (parent column order).
    /// A partitioned target's arbiter maps to the leaf unique index
    /// with the same key column names — this covers PARTITION OF
    /// children (`{leaf}_{constraint}`) and ATTACHed partitions (whose
    /// indexes keep their own names).
    pub(crate) key_names: Vec<Vec<String>>,
    /// v0.71: whether the arbiter was explicit (columns or constraint
    /// name). DO NOTHING without an arbiter arbitrates every usable
    /// leaf constraint instead of the parent's index list.
    pub(crate) explicit_arbiter: bool,
    /// v2.31: the explicit arbiter names a WITHOUT OVERLAPS
    /// constraint (exclusion arbiter; DO UPDATE was rejected at
    /// plan time with 0A000).
    pub(crate) wo_arbiter: bool,
    /// v2.44: the explicit arbiter names an EXCLUDE constraint
    /// (DO UPDATE / DO SELECT were rejected at plan time with
    /// 42809; a deferrable arbiter with 55000).
    pub(crate) excl_arbiter: Option<String>,
    /// v2.08: nulls_not_distinct of each arbiter index (parallel to
    /// `indexes`); a leaf index is arbiter-compatible only when its
    /// null treatment matches (PG19 execPartition.c
    /// IsIndexCompatibleAsArbiter).
    pub(crate) arbiter_nnd: Vec<bool>,
}

/// v1.99: the column name when an ON CONFLICT inference element is a
/// bare (possibly quoted) identifier, else None (an expression
/// element, matched against index expression keys instead).
pub(crate) fn arbiter_elem_bare_name(key: &str) -> Option<&str> {
    let inner = key
        .strip_prefix('"')
        .and_then(|k| k.strip_suffix('"'))
        .unwrap_or(key);
    if !inner.is_empty()
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !inner.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        Some(inner)
    } else {
        None
    }
}

/// v1.99: PG19's arbiter inference satisfaction rule
/// (indxpath.c infer_arbiter_indexes): an index matches an inference
/// specification when every index key is named by some element AND
/// every element is satisfied by some index key — an element
/// attribute (collation / operator class) left unspecified is a
/// wildcard, and a specified one must equal the key's.
pub(crate) fn arbiter_elems_match(
    key_texts: &[String],
    key_collates: &[Option<String>],
    key_opclasses: &[Option<String>],
    elems: &[crate::sql::ArbiterElem],
) -> bool {
    let attr = |v: &[Option<String>], i: usize| v.get(i).cloned().flatten();
    if key_texts.iter().any(|k| !elems.iter().any(|e| &e.key == k)) {
        return false;
    }
    elems.iter().all(|e| {
        key_texts.iter().enumerate().any(|(i, k)| {
            k == &e.key
                && e.collate
                    .as_ref()
                    .map_or(true, |c| attr(key_collates, i).as_ref() == Some(c))
                && e.opclass
                    .as_ref()
                    .map_or(true, |o| attr(key_opclasses, i).as_ref() == Some(o))
        })
    })
}

pub(crate) fn plan_upsert(
    eng: &Engine,
    ctx: &StmtCtx,
    table: &str,
    oc: &OnConflict,
    meta: &TableMeta,
) -> Result<UpsertPlan, ExecError> {
    // (index name, key column positions, key column names, backing
    // constraint name), sorted. v0.71: the constraint name maps a
    // partitioned target's arbiter to each leaf's backing index.
    // v0.22: temp tables have no backing indexes; their PRIMARY KEY /
    // UNIQUE constraints arbitrate ON CONFLICT directly.
    let t = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{table}\" does not exist")))?;
    // v0.71: partition children name constraint backing indexes
    // `{table}_{constraint}` (v0.70 convention); the constraint name is
    // the index name with that prefix stripped. Parents and plain
    // tables keep the historical `{constraint}` name.
    let is_child = t.partition.as_ref().is_some_and(|p| p.parent.is_some());
    // v2.08: the trailing bool is the index's nulls_not_distinct —
    // a column-list inference spec names no null treatment, so it
    // means NULLS DISTINCT and can only match a distinct index.
    let mut unique: Vec<(
        String,
        Vec<usize>,
        Vec<String>,
        Option<String>,
        Vec<Option<String>>,
        Vec<Option<String>>,
        bool,
    )> = if eng.db.is_temp_table(ctx.session, table) {
        let mut out = Vec::new();
        let mut push = |u: &UniqueDef| {
            let cols: Vec<usize> = u.cols.iter().filter_map(|c| t.column_index(c)).collect();
            if cols.len() == u.cols.len() {
                let n = cols.len();
                out.push((
                    u.name.clone(),
                    cols,
                    u.cols.clone(),
                    Some(u.name.clone()),
                    vec![None; n],
                    vec![None; n],
                    u.nulls_not_distinct,
                ));
            }
        };
        if let Some(pk) = &t.pkey {
            push(pk);
        }
        for u in &t.uniques {
            push(u);
        }
        out
    } else {
        eng.db
            .visible_indexes_for(table, ctx.snap, &ctx.all_xids, ctx.session)
            .into_iter()
            .filter(|ix| ix.def.unique && ix.def.planner_usable)
            .map(|ix| {
                // v0.71: only constraint-backed indexes (internal)
                // carry a constraint name for ON CONFLICT ON
                // CONSTRAINT and partitioned leaf mapping. A
                // standalone CREATE UNIQUE INDEX has no constraint
                // and no per-leaf backing index.
                let con = if !ix.def.internal {
                    None
                } else if is_child {
                    ix.def
                        .name
                        .strip_prefix(&format!("{table}_"))
                        .map(|s| s.to_string())
                } else {
                    Some(ix.def.name.clone())
                };
                (
                    ix.def.name.clone(),
                    ix.def.cols.clone(),
                    ix.def.col_names.clone(),
                    con,
                    ix.def.collates.clone(),
                    ix.def.opclasses.clone(),
                    ix.def.nulls_not_distinct,
                )
            })
            .collect()
    };
    unique.sort_by(|a, b| a.0.cmp(&b.0));
    let no_arbiter = || {
        exec_err(
            "42P10",
            "there is no unique or exclusion constraint matching the ON CONFLICT specification",
        )
    };
    let explicit_arbiter = !matches!(oc.arbiter, ConflictArbiter::None);
    // v2.31: ON CONFLICT ON CONSTRAINT naming a WITHOUT OVERLAPS
    // constraint: DO UPDATE is 0A000 (PG19); DO NOTHING arbitrates
    // on the exclusion constraint (handled in the insert loop).
    let mut wo_arbiter = false;
    if let ConflictArbiter::Constraint(cname) = &oc.arbiter {
        let wo_def = t
            .pkey
            .iter()
            .chain(t.uniques.iter())
            .find(|u| u.without_overlaps && &u.name == cname);
        if let Some(u) = wo_def {
            if matches!(oc.action, ConflictAction::DoUpdate { .. }) {
                return Err(exec_err(
                    "0A000",
                    "ON CONFLICT DO UPDATE not supported with exclusion constraints",
                ));
            }
            wo_arbiter = true;
            let cols: Vec<usize> = u.cols.iter().filter_map(|c| t.column_index(c)).collect();
            return Ok(UpsertPlan {
                indexes: vec![(u.name.clone(), cols)],
                set_cols: Vec::new(),
                action: oc.action.clone(),
                con_names: vec![Some(u.name.clone())],
                key_names: vec![u.cols.clone()],
                explicit_arbiter: true,
                arbiter_nnd: vec![false],
                wo_arbiter,
                excl_arbiter: None,
            });
        }
    }
    // v2.44: ON CONFLICT ON CONSTRAINT naming an EXCLUDE
    // constraint (PG19 plancat.c / execIndexing.c): a deferrable
    // arbiter is 55000; DO UPDATE and DO SELECT are 42809; DO
    // NOTHING arbitrates on the exclusion constraint (the insert
    // loop's exclusion probe absorbs the row).
    if let ConflictArbiter::Constraint(cname) = &oc.arbiter {
        if let Some(x) = t.excls.iter().find(|x| &x.name == cname) {
            if x.deferrable {
                return Err(exec_err(
                    "55000",
                    "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
                ));
            }
            if matches!(
                oc.action,
                ConflictAction::DoUpdate { .. } | ConflictAction::DoSelect { .. }
            ) {
                return Err(exec_err(
                    "42809",
                    "ON CONFLICT DO UPDATE not supported with exclusion constraints",
                ));
            }
            let cols: Vec<usize> = x
                .elems
                .iter()
                .filter_map(|e| match &e.expr {
                    Expr::Column { name, .. } => t.column_index(name),
                    _ => None,
                })
                .collect();
            let key_names: Vec<String> = x
                .elems
                .iter()
                .map(|e| crate::exec::indexes::excl_elem_label(t, e))
                .collect();
            return Ok(UpsertPlan {
                indexes: vec![(x.name.clone(), cols)],
                set_cols: Vec::new(),
                action: oc.action.clone(),
                con_names: vec![Some(x.name.clone())],
                key_names: vec![key_names],
                explicit_arbiter: true,
                arbiter_nnd: vec![false],
                wo_arbiter: false,
                excl_arbiter: Some(x.name.clone()),
            });
        }
    }
    // v2.44: inference specification matching an EXCLUDE
    // constraint whose elements are all plain columns (PG19
    // infer_arbiter_indexes considers exclusion indexes too; the
    // element column set must match exactly and the constraint
    // must not be partial — this engine's arbiter model carries
    // no inference predicate). Same action rules as the named
    // form: deferrable 55000, DO UPDATE / DO SELECT 42809.
    if let ConflictArbiter::Columns(cols) = &oc.arbiter {
        let want: Vec<Option<&str>> = cols
            .iter()
            .map(|c| arbiter_elem_bare_name(&c.key))
            .collect();
        if want.iter().all(|w| w.is_some()) {
            let want: Vec<&str> = want.into_iter().map(|w| w.unwrap()).collect();
            let hit = t.excls.iter().find(|x| {
                x.predicate.is_none()
                    && x.elems.len() == want.len()
                    && x.elems
                        .iter()
                        .zip(want.iter())
                        .all(|(e, w)| matches!(&e.expr, Expr::Column { name, .. } if name == w))
            });
            if let Some(x) = hit {
                if x.deferrable {
                    return Err(exec_err(
                        "55000",
                        "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
                    ));
                }
                if matches!(
                    oc.action,
                    ConflictAction::DoUpdate { .. } | ConflictAction::DoSelect { .. }
                ) {
                    return Err(exec_err(
                        "42809",
                        "ON CONFLICT DO UPDATE not supported with exclusion constraints",
                    ));
                }
                let pos: Vec<usize> = x
                    .elems
                    .iter()
                    .filter_map(|e| match &e.expr {
                        Expr::Column { name, .. } => t.column_index(name),
                        _ => None,
                    })
                    .collect();
                let key_names: Vec<String> = x
                    .elems
                    .iter()
                    .map(|e| crate::exec::indexes::excl_elem_label(t, e))
                    .collect();
                return Ok(UpsertPlan {
                    indexes: vec![(x.name.clone(), pos)],
                    set_cols: Vec::new(),
                    action: oc.action.clone(),
                    con_names: vec![Some(x.name.clone())],
                    key_names: vec![key_names],
                    explicit_arbiter: true,
                    arbiter_nnd: vec![false],
                    wo_arbiter: false,
                    excl_arbiter: Some(x.name.clone()),
                });
            }
        }
    }
    // v2.08: the trailing bool carries the arbiter's null treatment.
    let resolved: Vec<(String, Vec<usize>, Option<String>, bool)> = match &oc.arbiter {
        ConflictArbiter::None => {
            if let ConflictAction::DoUpdate { .. } = &oc.action {
                return Err(exec_err(
                    "42601",
                    "ON CONFLICT DO UPDATE requires inference specification or constraint name",
                ));
            }
            // DO NOTHING without an arbiter: every unique index arbitrates.
            unique
                .iter()
                .map(|(n, cols, _, con, _, _, nnd)| (n.clone(), cols.clone(), con.clone(), *nnd))
                .collect()
        }
        ConflictArbiter::Columns(cols) => {
            // v1.99: bare-name elements must name target columns
            // (42703, PG19); expression elements are matched against
            // index expression keys instead.
            for e in cols {
                let bare = arbiter_elem_bare_name(&e.key);
                if let Some(name) = bare {
                    if meta.column_index(name).is_none() {
                        return Err(exec_err(
                            "42703",
                            format!(
                                "column \"{}\" of relation \"{}\" does not exist",
                                name, table
                            ),
                        ));
                    }
                }
            }
            // v2.08: an inference spec without a null treatment is
            // NULLS DISTINCT (PG19 IndexStmt default), so an NND
            // index never satisfies it — even when it is the only
            // unique index on those columns (the conflict then
            // surfaces as the NND index's own 23505, per PG).
            // v2.29: prefer a constraint-backed candidate over a
            // standalone index when both match the inference spec.
            // PG picks by index OID order; constraint indexes are
            // created with their table, before any later standalone
            // index, so this mirrors PG's pick — and it matters now
            // that CREATE INDEX ON ONLY parses: a standalone unique
            // index on a partitioned table may have no per-leaf
            // backing index to arbitrate with (partition_info's
            // non-valid parent index case), while the PRIMARY KEY
            // created with the table does.
            let found = unique
                .iter()
                .find(|(_, _, cn, con, co, op, nnd)| {
                    con.is_some() && !*nnd && arbiter_elems_match(cn, co, op, cols)
                })
                .or_else(|| {
                    unique.iter().find(|(_, _, cn, _, co, op, nnd)| {
                        !*nnd && arbiter_elems_match(cn, co, op, cols)
                    })
                });
            match found {
                Some((n, pcols, _, con, _, _, nnd)) => {
                    vec![(n.clone(), pcols.clone(), con.clone(), *nnd)]
                }
                None => {
                    // v1.99: the inference may still be satisfied by
                    // a catalog-only unique index (expression /
                    // partial — never built in this engine). PG19
                    // accepts the statement; execution degrades to
                    // the no-arbiter path (DO NOTHING inserts plain;
                    // DO UPDATE still 42P10s below, since it cannot
                    // arbitrate without index entries). EXPLAIN only
                    // needs the validation, which now succeeds.
                    let catalog_match = !eng.db.is_temp_table(ctx.session, table)
                        && eng
                            .db
                            .visible_indexes_for(table, ctx.snap, &ctx.all_xids, ctx.session)
                            .iter()
                            .any(|ix| {
                                ix.def.unique
                                    && !ix.def.without_overlaps
                                    && !ix.def.nulls_not_distinct
                                    && arbiter_elems_match(
                                        &ix.def.col_names,
                                        &ix.def.collates,
                                        &ix.def.opclasses,
                                        cols,
                                    )
                            });
                    if catalog_match && !matches!(oc.action, ConflictAction::DoUpdate { .. }) {
                        Vec::new()
                    } else {
                        return Err(no_arbiter());
                    }
                }
            }
        }
        // v0.71: match the constraint name as well as the index name, so
        // ON CONFLICT ON CONSTRAINT works against sub-partitioned
        // intermediates (whose backing indexes are `{table}_{constraint}`).
        // v0.71: only actual constraints match (con.is_some()); a
        // standalone CREATE UNIQUE INDEX is not a constraint (42P10).
        ConflictArbiter::Constraint(name) => unique
            .iter()
            .find(|(_, _, _, con, _, _, _)| con.as_deref() == Some(name.as_str()))
            .map(|(n, cols, _, con, _, _, nnd)| vec![(n.clone(), cols.clone(), con.clone(), *nnd)])
            .ok_or_else(no_arbiter)?,
    };
    let indexes: Vec<(String, Vec<usize>)> = resolved
        .iter()
        .map(|(n, cols, _, _)| (n.clone(), cols.clone()))
        .collect();
    let con_names: Vec<Option<String>> =
        resolved.iter().map(|(_, _, con, _)| con.clone()).collect();
    let arbiter_nnd: Vec<bool> = resolved.iter().map(|(_, _, _, nnd)| *nnd).collect();
    let key_names: Vec<Vec<String>> = resolved
        .iter()
        .map(|(_, cols, _, _)| {
            cols.iter()
                .map(|&p| meta.columns[p].0.clone())
                .collect::<Vec<_>>()
        })
        .collect();
    if indexes.is_empty() {
        // No unique index to arbitrate: DO NOTHING degrades to a plain
        // insert; DO UPDATE (already rejected without an arbiter) would be
        // meaningless.
        if let ConflictAction::DoUpdate { .. } = &oc.action {
            return Err(no_arbiter());
        }
    }
    // Validate DO UPDATE's target columns once.
    let mut set_cols = Vec::new();
    if let ConflictAction::DoUpdate { sets, .. } = &oc.action {
        // v0.12: duplicate SET targets are 42701 in PostgreSQL.
        // v2.40: subscripted assignments to the same column compose.
        check_dup_set_cols(sets)?;
        for (name, _) in sets {
            set_cols.push(meta.column_index(name).ok_or_else(|| {
                exec_err(
                    "42703",
                    format!(
                        "column \"{}\" of relation \"{}\" does not exist",
                        name, table
                    ),
                )
            })?);
        }
    }
    // v2.40: compose repeated subscripted DO UPDATE assignments.
    let action = match &oc.action {
        ConflictAction::DoUpdate { sets, where_ } => ConflictAction::DoUpdate {
            sets: compose_subscript_sets(sets),
            where_: where_.clone(),
        },
        other => other.clone(),
    };
    Ok(UpsertPlan {
        indexes,
        set_cols,
        action,
        con_names,
        key_names,
        explicit_arbiter,
        arbiter_nnd,
        wo_arbiter,
        excl_arbiter: None,
    })
}

/// v2.40: is this SET expression a subscripted assignment (the
/// parser's desugar for `col[...] = ...` targets)?
pub(crate) fn is_subscript_assign_expr(e: &Expr) -> bool {
    matches!(e, Expr::Func { name, .. } if name == "__jsonb_subscript_assign"
        || name == "__array_subscript_assign" || name == "__point_subscript_assign"
        || name == "__array_slice_assign")
}

/// v2.40: PG19 composes multiple subscripted assignments to the
/// same column in one SET list: each applies to the result of the
/// previous one (transformUpdateTargetList folds the indirection
/// assignments). Chain them by folding each later assignment's
/// base argument into the previous assignment expression.
pub(crate) fn compose_subscript_sets(sets: &[(String, Expr)]) -> Vec<(String, Expr)> {
    let mut out: Vec<(String, Expr)> = Vec::with_capacity(sets.len());
    for (name, expr) in sets {
        let mut expr = expr.clone();
        if is_subscript_assign_expr(&expr) {
            let prev = out
                .iter()
                .rev()
                .find(|(n, e)| n == name && is_subscript_assign_expr(e))
                .map(|(_, e)| e.clone());
            if let Some(prev) = prev {
                if let Expr::Func { args, .. } = &mut expr {
                    if !args.is_empty() {
                        args[0] = prev;
                    }
                }
            }
        }
        out.push((name.clone(), expr));
    }
    out
}

/// v2.40: duplicate SET targets are 42701 in PostgreSQL — except
/// when every assignment to the column is a subscripted one, which
/// PG19 composes instead of rejecting.
pub(crate) fn check_dup_set_cols(sets: &[(String, Expr)]) -> Result<(), ExecError> {
    let mut seen = std::collections::HashSet::new();
    for (name, _) in sets {
        if !seen.insert(name) {
            let all_sub = sets
                .iter()
                .filter(|(n, _)| n == name)
                .all(|(_, e)| is_subscript_assign_expr(e));
            if !all_sub {
                return Err(exec_err(
                    "42701",
                    format!("multiple assignments to same column \"{}\"", name),
                ));
            }
        }
    }
    Ok(())
}

/// v0.10: current values of one row version, by id.
pub(crate) fn row_values_by_id(eng: &Engine, ctx: &StmtCtx, table: &str, id: u64) -> Option<Row> {
    let t = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)?;
    let pos = t.row_pos(id)?;
    Some(t.rows[pos].values.clone())
}

/// v0.10: serialize an arbiter key for same-statement conflict tracking.
pub(crate) fn arbiter_key(values: &[Value], key_cols: &[usize]) -> Vec<u8> {
    let mut out = Vec::new();
    for &c in key_cols {
        value_key(&values[c], &mut out);
        out.push(0xff);
    }
    out
}

/// v0.71: route one candidate row to its leaf for ON CONFLICT
/// arbitration (PG19: tuple routing happens before the arbiter index is
/// mapped to the leaf). Mirrors `route_partition_inserts` for a single
/// row: a leaf validates its bound; a sub-partitioned intermediate
/// validates its bound then routes to descendant leaves.
pub(crate) fn find_row_leaf(
    eng: &mut Engine,
    ctx: &StmtCtx,
    table: &str,
    values: &Row,
) -> Result<String, ExecError> {
    let (pinfo, table_cols) = {
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("target still visible; engine lock held throughout");
        match &t.partition {
            Some(p) => (p.clone(), t.columns.clone()),
            None => return Ok(table.to_string()),
        }
    };
    if pinfo.bound.is_some() {
        check_leaf_bound(eng, ctx, table, &pinfo, &table_cols, &values[..])?;
        if pinfo.children.is_empty() {
            return Ok(table.to_string());
        }
        // Sub-partitioned intermediate: fall through and route to
        // descendant leaves.
    }
    find_partition_leaf(eng, ctx, table, &pinfo, &table_cols, &values[..])
}

/// v0.71: remap a parent-order row to a leaf's column order (the inverse
/// of `remap_row_to_parent`).
pub(crate) fn remap_parent_to_leaf(
    parent_cols: &[(String, ColType)],
    leaf_cols: &[(String, ColType)],
    values: &[Value],
) -> Vec<Value> {
    leaf_cols
        .iter()
        .map(|(ln, _)| {
            parent_cols
                .iter()
                .position(|(pn, _)| pn == ln)
                .map(|i| values[i].clone())
                .unwrap_or(Value::Null)
        })
        .collect()
}

/// v0.71: per-leaf ON CONFLICT resolution for a partitioned target.
pub(crate) struct LeafUpsertCtx {
    /// The leaf's column list (for parent<->leaf remapping).
    pub(crate) cols: Vec<(String, ColType)>,
    /// The plan's explicit arbiter mapped to this leaf's backing
    /// indexes: (leaf index name, leaf key positions, v2.08
    /// nulls_not_distinct).
    pub(crate) arbiters: Vec<(String, Vec<usize>, bool)>,
    /// Every unique index on the leaf, for DO NOTHING without an
    /// arbiter (PG19: the individual leaf partitions' constraints are
    /// considered, not the whole hierarchy's).
    pub(crate) all_unique: Vec<(String, Vec<usize>, bool)>,
}

/// v0.71: build the per-leaf upsert context: map the parent arbiter
/// index to the corresponding leaf index (PG19), like
/// `get_partition_parent(indexOid, true)` inverted. A standalone
/// unique index on the parent has no per-leaf enforcement in this
/// engine, so an explicit arbiter that maps to one is an honest 42P10.
pub(crate) fn leaf_upsert_ctx(
    eng: &Engine,
    ctx: &StmtCtx,
    plan: &UpsertPlan,
    leaf: &str,
) -> Result<LeafUpsertCtx, ExecError> {
    let cols = {
        let lt = eng
            .db
            .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("leaf still visible; engine lock held throughout");
        lt.columns.clone()
    };
    let no_arbiter = || {
        exec_err(
            "42P10",
            "there is no unique or exclusion constraint matching the ON CONFLICT specification",
        )
    };
    let mut arbiters = Vec::with_capacity(plan.key_names.len());
    if plan.explicit_arbiter {
        for ((key_names, con), want_nnd) in plan
            .key_names
            .iter()
            .zip(plan.con_names.iter())
            .zip(plan.arbiter_nnd.iter())
        {
            // v0.71: map the parent arbiter to the leaf unique index with
            // the same key column names. This covers PARTITION OF
            // children (v0.70 `{leaf}_{constraint}` naming) and ATTACHed
            // partitions (which keep their own index names). A standalone
            // parent unique index (con == None) has no per-leaf backing
            // index in this engine. v2.08: the leaf index must also
            // match the arbiter's null treatment (PG19
            // IsIndexCompatibleAsArbiter).
            let found = con.as_ref().and_then(|_| {
                eng.db
                    .visible_indexes_for(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .into_iter()
                    .filter(|ix| ix.def.unique && ix.def.planner_usable)
                    .find(|ix| {
                        ix.def.col_names == *key_names && ix.def.nulls_not_distinct == *want_nnd
                    })
                    .map(|ix| {
                        (
                            ix.def.name.clone(),
                            ix.def.cols.clone(),
                            ix.def.nulls_not_distinct,
                        )
                    })
            });
            match found {
                Some(pair) => arbiters.push(pair),
                None => return Err(no_arbiter()),
            }
        }
    }
    let all_unique: Vec<(String, Vec<usize>, bool)> = eng
        .db
        .visible_indexes_for(leaf, ctx.snap, &ctx.all_xids, ctx.session)
        .into_iter()
        .filter(|ix| ix.def.unique && ix.def.planner_usable)
        .map(|ix| {
            (
                ix.def.name.clone(),
                ix.def.cols.clone(),
                ix.def.nulls_not_distinct,
            )
        })
        .collect();
    Ok(LeafUpsertCtx {
        cols,
        arbiters,
        all_unique,
    })
}

/// v0.71: name a leaf backing index (`{leaf}_{constraint}`) by its
/// constraint in 23505 messages, like Postgres names the constraint
/// rather than the partition's index.
pub(crate) fn leaf_constraint_name(
    eng: &Engine,
    ctx: &StmtCtx,
    leaf: &str,
    index_name: &str,
) -> String {
    if let Some(con) = index_name.strip_prefix(&format!("{leaf}_")) {
        if let Some(t) = eng
            .db
            .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
        {
            let known = t.pkey.as_ref().is_some_and(|p| p.name == con)
                || t.uniques.iter().any(|u| u.name == con);
            if known {
                return con.to_string();
            }
        }
    }
    index_name.to_string()
}

/// v0.37: name of the toast table for a main-table OID, as PG names it
/// (`pg_toast.pg_toast_<oid>`).
pub(crate) fn toast_table_name(oid: u32) -> String {
    format!("pg_toast.pg_toast_{}", oid)
}

/// v0.37: find the visible toast table's name by its OID.
pub(crate) fn toast_table_name_by_oid(
    eng: &Engine,
    oid: u32,
    snap: &crate::storage::Snapshot,
    own: u64,
) -> Option<String> {
    eng.db
        .tables
        .iter()
        .filter_map(|(n, vs)| {
            vs.iter()
                .find(|v| v.oid == oid && crate::storage::table_visible(v, snap, &[own]))
                .map(|_| n.clone())
        })
        .next()
}

/// v0.37: ensure the toast table exists for `table_name`, creating it
/// (with its own OID) on first use, like PG's `toast_save_datum`
/// creating the toast relation lazily. Returns the toast table name.
/// v0.37: build the toast table value for a main-table OID. PG names it
/// `pg_toast.pg_toast_<oid>` and creates it at CREATE TABLE; toast
/// tables are never themselves toasted (all-PLAIN storage).
pub(crate) fn new_toast_table(toast_oid: u32, owner: &str, xmin: u64) -> Table {
    let mut tt = Table::new(
        vec![
            ("chunk_id".to_string(), ColType::Int),
            ("chunk_seq".to_string(), ColType::Int),
            ("chunk_data".to_string(), ColType::Bytea),
        ],
        xmin,
    );
    tt.oid = toast_oid;
    tt.owner = owner.to_string();
    // Toast tables are never themselves toasted.
    tt.col_storage = vec![
        toast_storage::PLAIN,
        toast_storage::PLAIN,
        toast_storage::PLAIN,
    ];
    tt
}

/// v0.37: create the toast table for a main table that has toastable
/// columns but no toast table yet, and link it via `toast_relid`. PG
/// creates the toast table at CREATE TABLE; for ALTER ADD COLUMN we
/// create it when the first toastable column appears. The toast
/// table's own CREATE is staged as a write op (like the main table's),
/// so ROLLBACK and WAL replay both see it. No-op when the table
/// already has one, has no toastable columns, or is a temp table
/// (temp tables are session-local and skip TOAST; values stay inline).
pub(crate) fn ensure_toast_table_eager(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table_name: &str,
    main_table: &mut Table,
) {
    if main_table.toast_relid != 0 {
        return;
    }
    if !main_table.columns.iter().any(|(_, ty)| ty.is_toastable()) {
        return;
    }
    if eng
        .db
        .temp_tables
        .get(&ctx.session)
        .is_some_and(|m| m.contains_key(table_name))
    {
        return;
    }
    let toast_name = toast_table_name(main_table.oid);
    // v2.69 (cluster B4): a toast table dropped only at the link
    // level (reltoastrelid zeroed by a rewrite that left every
    // column PLAIN) still exists under its deterministic name;
    // re-link to it instead of colliding with a fresh CREATE.
    if let Some(existing) = eng
        .db
        .tables
        .get(&toast_name)
        .and_then(|vs| vs.last())
        .filter(|t| t.dropped_xmax == 0)
    {
        main_table.toast_relid = existing.oid;
        return;
    }
    let toast_oid = eng.db.alloc_oid();
    let tt = new_toast_table(toast_oid, &ctx.role, ctx.own);
    eng.db
        .tables
        .entry(toast_name.clone())
        .or_default()
        .push(tt);
    main_table.toast_relid = toast_oid;
    ctx.writes.push(WriteOp::CreateTable { name: toast_name });
}

pub(crate) fn ensure_toast_table(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table_name: &str,
) -> Result<String, ExecError> {
    let (oid, toast_relid) = {
        let t = eng
            .db
            .find_table(table_name, ctx.snap, &ctx.all_xids, ctx.session)
            .ok_or_else(|| {
                exec_err(
                    "42P01",
                    format!("relation \"{}\" does not exist", table_name),
                )
            })?;
        (t.oid, t.toast_relid)
    };
    if toast_relid != 0 {
        // Toast table already exists; find its name by OID.
        if let Some(name) = toast_table_name_by_oid(eng, toast_relid, ctx.snap, ctx.own) {
            return Ok(name);
        }
        // Fell through: toast_relid points nowhere (shouldn't happen).
    }
    // Create the toast table: (chunk_id oid, chunk_seq int4, chunk_data bytea).
    let toast_name = toast_table_name(oid);
    let toast_oid = eng.db.alloc_oid();
    let tt = new_toast_table(toast_oid, &ctx.role, ctx.own);
    eng.db
        .tables
        .entry(toast_name.clone())
        .or_default()
        .push(tt);
    // Record the toast table OID on the main table.
    {
        let t = eng
            .db
            .find_table_mut(table_name, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible");
        t.toast_relid = toast_oid;
    }
    ctx.writes.push(WriteOp::CreateTable {
        name: toast_name.clone(),
    });
    // v1.05: the reltoastrelid link is a catalog mutation like any
    // other — stage it as its own write op so ROLLBACK restores the
    // previous link and the WAL replays it (RGSWAL19). Without this the
    // main table's toast_relid would be lost on crash recovery.
    ctx.writes.push(WriteOp::SetToastRelid {
        table: table_name.to_string(),
        toast_relid: toast_oid,
        prev: 0,
    });
    Ok(toast_name)
}

/// v0.37: apply TOAST to a freshly inserted row. Plans storage
/// via `toast::plan_toast`, allocates value ids, records `toast_info`,
/// writes out-of-line chunks to the toast table, and stamps the row's
/// `toast` flags. Values stay detoasted in the main row (the flags are
/// metadata); chunks are derived data for `pg_class.reltoastrelid`.
pub(crate) fn toast_new_row(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table_name: &str,
    row_id: u64,
    values: &Row,
) -> Result<(), ExecError> {
    toast_row_impl(eng, ctx, table_name, row_id, values, None)
}

/// v1.05: apply TOAST to an UPDATE's new row version, following PG19's
/// `heap_update` → `heap_toast_insert_or_update(relation, newtup,
/// &oldtup)` (`heaptoast.c` / `toast_helper.c`, REL_19_STABLE):
/// - columns whose datum is unchanged keep the old toast value id
///   (PG's `TOASTCOL_IGNORE` fast path) — no new chunks are written
///   and the old ones are not deleted;
/// - changed columns are re-toasted with fresh value ids, and every
///   old value id not carried forward has its chunks deleted
///   (`toast_tuple_cleanup` → `toast_delete_datum`).
///
/// `old_values`/`old_toast` are the superseded version's detoasted
/// values and per-column toast flags in table column order. Both the
/// new chunks and the deletions are staged as `WriteOp`s, so ROLLBACK
/// restores the pre-update state exactly and the WAL replays it.
pub(crate) fn toast_update_row(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table_name: &str,
    row_id: u64,
    old_values: &Row,
    old_toast: &[u32],
    values: &Row,
) -> Result<(), ExecError> {
    toast_row_impl(
        eng,
        ctx,
        table_name,
        row_id,
        values,
        Some((old_values, old_toast)),
    )
}

pub(crate) fn toast_row_impl(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table_name: &str,
    row_id: u64,
    values: &Row,
    old: Option<(&Row, &[u32])>,
) -> Result<(), ExecError> {
    // v0.37: temp tables are session-local and skip TOAST (values stay
    // inline, always correct); they never get a toast table, so there
    // is nothing to spill to.
    if eng
        .db
        .temp_tables
        .get(&ctx.session)
        .is_some_and(|m| m.contains_key(table_name))
    {
        return Ok(());
    }
    // v0.41: compression uses the session's default_toast_compression
    // GUC unless the column has an explicit COMPRESSION method.
    const COMPRESS_OK: bool = true;
    // Phase 1: plan with a shared borrow. v1.05: updates also compute
    // the unchanged-column reuse mask (PG19 TOASTCOL_IGNORE).
    let (plan, reuse) = {
        let t = eng
            .db
            .find_table(table_name, ctx.snap, &ctx.all_xids, ctx.session)
            .ok_or_else(|| {
                exec_err(
                    "42P01",
                    format!("relation \"{}\" does not exist", table_name),
                )
            })?;
        let reuse: Vec<Option<bool>> = match &old {
            Some((old_values, old_toast)) => {
                crate::toast::toast_update_reuse(old_values, old_toast, values, &t.toast_info)
            }
            None => vec![None; values.len()],
        };
        let plan = crate::toast::plan_toast(
            t,
            values,
            COMPRESS_OK,
            ctx.default_toast_compression,
            &reuse,
        );
        (plan, reuse)
    };
    // v1.05: a reused column's preset plan is External, so the all-Plain
    // early return must not fire when any column is reused (phase 2
    // still has to stamp the carried-forward flags). It also must not
    // fire on UPDATE when the old row had out-of-line values: phase 4
    // has to delete those chunks transactionally (a toasted -> inline
    // UPDATE would otherwise leave them for the non-WAL-logged vacuum,
    // resurrecting them on crash recovery).
    let has_old_toast = old.is_some_and(|(_, old_toast)| old_toast.iter().any(|v| *v != 0));
    if !has_old_toast
        && reuse.iter().all(|r| r.is_none())
        && plan.iter().all(|p| *p == crate::toast::ToastPlan::Plain)
    {
        return Ok(());
    }
    // Phase 2: allocate value ids, record toast_info, collect chunks,
    // and stamp the row's flags (mutable table borrow).
    let (chunks, doomed): (Vec<(u32, Vec<u8>)>, Vec<u32>) = {
        let t = eng
            .db
            .find_table_mut(table_name, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible");
        let mut flags = vec![0u32; values.len()];
        let mut chunks = Vec::new();
        for (i, p) in plan.iter().enumerate() {
            // v1.05: unchanged column — keep the old value id, write no
            // chunks, record no toast_info (PG19 TOASTCOL_IGNORE).
            if reuse.get(i).copied().flatten().is_some() {
                flags[i] = old
                    .and_then(|(_, old_toast)| old_toast.get(i).copied())
                    .unwrap_or(0);
                continue;
            }
            if *p == crate::toast::ToastPlan::Plain {
                continue;
            }
            let vid = t.next_value_id;
            t.next_value_id += 1;
            let compressed = matches!(
                p,
                crate::toast::ToastPlan::Compressed | crate::toast::ToastPlan::CompressedExternal
            );
            // v0.41: the column's explicit method, else the session GUC
            // (PG resolves invalid/default attcompression at write time).
            let method = t
                .col_compression
                .get(i)
                .copied()
                .flatten()
                .unwrap_or(ctx.default_toast_compression);
            crate::toast::record_toast_info(t, vid, compressed, method);
            flags[i] = vid;
            if let Some(bytes) = crate::toast::out_of_line_bytes(values, i, *p, COMPRESS_OK, method)
            {
                chunks.push((vid, bytes));
            }
        }
        if let Some(pos) = t.row_pos(row_id) {
            if let Some(r) = t.rows.get_mut(pos) {
                r.toast = flags;
            }
        }
        // v1.05: old value ids not carried into the new version lose
        // their chunks (PG19 toast_tuple_cleanup → toast_delete_datum).
        let doomed: Vec<u32> = match &old {
            Some((_, old_toast)) => old_toast
                .iter()
                .enumerate()
                .filter(|(i, vid)| **vid != 0 && reuse.get(*i).copied().flatten().is_none())
                .map(|(_, vid)| *vid)
                .collect(),
            None => Vec::new(),
        };
        (chunks, doomed)
    };
    // Phase 3: write chunks to the toast table.
    // Pre-allocate chunk row ids (the table borrow below conflicts).
    let n_chunks: usize = chunks
        .iter()
        .map(|(_, b)| crate::toast::chunk_bytes(b).len())
        .sum();
    let mut chunk_ids = Vec::with_capacity(n_chunks);
    for _ in 0..n_chunks {
        chunk_ids.push(eng.alloc_row_id());
    }
    // v0.37: ensure the toast table exists if the table has any
    // toastable columns (like PG, which creates it at CREATE TABLE).
    // This sets reltoastrelid even when no chunks are needed yet.
    let has_toastable = {
        let t = eng
            .db
            .find_table(table_name, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible");
        t.columns.iter().any(|(_, ty)| ty.is_toastable())
    };
    if has_toastable {
        let toast_name = ensure_toast_table(eng, ctx, table_name)?;
        if !chunks.is_empty() {
            let tt = eng
                .db
                .find_table_mut(&toast_name, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("toast table just created");
            let mut id_iter = chunk_ids.into_iter();
            for (vid, bytes) in chunks {
                for (seq, chunk) in crate::toast::chunk_bytes(&bytes).iter().enumerate() {
                    let cid = id_iter.next().expect("pre-allocated");
                    tt.push_version(RowVersion::plain(
                        cid,
                        Row::new(vec![
                            Value::Int(vid as i64),
                            Value::Int(seq as i64),
                            Value::Bytea(chunk.to_vec()),
                        ]),
                        ctx.write_xid,
                    ));
                    // v0.37: chunks are real rows — stage the write op so
                    // ROLLBACK removes them and the WAL replays them.
                    ctx.writes.push(WriteOp::InsertRow {
                        table: toast_name.clone(),
                        row_id: cid,
                    });
                }
            }
        }
    }
    // Phase 4 (v1.05): delete the superseded value ids' chunks, like
    // PG19's toast_tuple_cleanup at heap_update time. Transactional and
    // WAL-logged (toast_delete_chunks stages DeleteRow ops), so unlike
    // the old commit-time vacuum reap the deletions survive crashes
    // and stay invisible to concurrent snapshots until commit.
    if !doomed.is_empty() {
        toast_delete_chunks(eng, ctx, table_name, &doomed)?;
    }
    Ok(())
}

/// v0.39: delete the out-of-line toast chunks for the given value ids.
/// PostgreSQL's `heap_delete` calls `heap_toast_delete` immediately when
/// the deleted tuple has external attributes (heapam.c); the chunk rows
/// are staged as `WriteOp::DeleteRow` so the deletions are transactional
/// (WAL-logged, restored on ROLLBACK by the DeleteRow undo). A no-op when
/// the table has no toast table or none of the value ids is toasted.
pub(crate) fn toast_delete_chunks(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table_name: &str,
    vids: &[u32],
) -> Result<(), ExecError> {
    if vids.is_empty() {
        return Ok(());
    }
    let toast_name = {
        let t = match eng
            .db
            .find_table(table_name, ctx.snap, &ctx.all_xids, ctx.session)
        {
            Some(t) => t,
            None => return Ok(()),
        };
        if t.toast_relid == 0 {
            return Ok(());
        }
        match toast_table_name_by_oid(eng, t.toast_relid, ctx.snap, ctx.own) {
            Some(n) => n,
            None => return Ok(()),
        }
    };
    // Collect the live chunk rows first; the mutation below needs the
    // table mutably.
    let chunk_rows: Vec<(u64, u64)> =
        match eng
            .db
            .find_table(&toast_name, ctx.snap, &ctx.all_xids, ctx.session)
        {
            Some(tt) => tt
                .rows
                .iter()
                .filter(|r| r.xmax == 0)
                .filter_map(|r| match r.values.first() {
                    Some(Value::Int(vid)) if vids.contains(&(*vid as u32)) => Some((r.id, r.xmax)),
                    _ => None,
                })
                .collect(),
            None => return Ok(()),
        };
    if chunk_rows.is_empty() {
        return Ok(());
    }
    let tt = eng
        .db
        .find_table_mut(&toast_name, ctx.snap, &ctx.all_xids, ctx.session)
        .expect("toast table still visible; engine lock held throughout");
    for (cid, prev_xmax) in chunk_rows {
        let Some(pos) = tt.row_pos(cid) else {
            continue;
        };
        tt.rows[pos].xmax = ctx.write_xid;
        ctx.writes.push(WriteOp::DeleteRow {
            table: toast_name.clone(),
            row_id: cid,
            prev_xmax,
        });
    }
    Ok(())
}

/// v0.48: apply pre-built `(row id, row)` inserts to a table: push row
/// versions, record undo write ops, TOAST wide values, and maintain
/// indexes. Shared by INSERT and CREATE TABLE AS.
pub(crate) fn apply_row_inserts(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    inserts: &[(u64, Row)],
) -> Result<(), ExecError> {
    {
        let t = eng
            .db
            .find_table_mut(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible; engine lock held throughout");
        for (id, values) in inserts {
            t.push_version(RowVersion::plain(*id, values.clone(), ctx.write_xid));
            ctx.writes.push(WriteOp::InsertRow {
                table: table.to_string(),
                row_id: *id,
            });
        }
    }
    // v0.37: TOAST the new rows (separate borrows inside).
    for (id, values) in inserts {
        toast_new_row(eng, ctx, table, *id, values)?;
    }
    // v2.55 finisher: one target-index computation for the batch
    // (see Database::index_insert_batch).
    eng.db.index_insert_batch(table, inserts, ctx.session);
    Ok(())
}

/// v0.48: `CREATE TABLE ... AS <query>` (PG19 createas.c / intorel.c).
/// The query runs first — parse analysis and execution must succeed
/// before anything is created (statement atomicity). The table's
/// columns are inferred from the query's output names and types;
/// explicit aliases rename them positionally. Completes with
/// `SELECT <n>`, like PostgreSQL.
///
/// Honest deviation: `WITH NO DATA` still executes the query and
/// discards the rows (Postgres skips execution); observable only via
/// volatile functions in the query.
#[allow(clippy::too_many_arguments)]
/// v1.97: the named composite type a CTAS select item produces,
/// when it is statically known (see exec_create_table_as).
fn ctas_item_composite(
    eng: &Engine,
    ctx: &StmtCtx,
    select: &SelectStmt,
    expr: &Expr,
) -> Option<String> {
    match expr {
        Expr::CastNamed { name: ty_name, .. } => eng
            .db
            .types
            .get(ty_name)
            .filter(|st| st.composite.is_some())
            .map(|_| ty_name.clone()),
        Expr::Column { table, name } => {
            for item in &select.from {
                let crate::sql::FromItem::Table {
                    name: tname, alias, ..
                } = item
                else {
                    continue;
                };
                if let Some(q) = table {
                    if q != tname && alias.as_deref() != Some(q.as_str()) {
                        continue;
                    }
                }
                let Some(t) = eng
                    .db
                    .find_table(tname, ctx.snap, &ctx.all_xids, ctx.session)
                else {
                    continue;
                };
                if let Some(ci) = t.column_index(name) {
                    return t.composite_types.get(ci).cloned().flatten();
                }
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn exec_create_table_as(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    col_aliases: &[String],
    select: &SelectStmt,
    temp: bool,
    if_not_exists: bool,
    with_data: bool,
) -> Result<ExecResult, ExecError> {
    // v1.96: USAGE on cast targets in the query (PG19 parse-time).
    check_select_cast_usages(eng, ctx, select)?;
    // Existence check first, like CREATE TABLE (42P07).
    // v2.49: a TEMP CTAS checks only the temp namespace — PG temp
    // tables shadow permanent ones, so CREATE TEMP TABLE point_tbl
    // AS SELECT * FROM public.point_tbl is legal even though a
    // permanent point_tbl exists (create_index geometry section).
    let exists = if temp {
        eng.db.is_temp_table(ctx.session, name)
    } else {
        eng.db
            .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
            .is_some()
            || eng.db.find_view(name, ctx.snap, ctx.own).is_some()
    };
    if exists {
        if if_not_exists {
            // PG: NOTICE "relation already exists, skipping", tag SELECT 0.
            return Ok(ExecResult::Command {
                tag: "SELECT 0".to_string(),
            });
        }
        return Err(exec_err(
            "42P07",
            format!("relation \"{}\" already exists", name),
        ));
    }
    // Run the query before creating anything.
    let mut lock_ids: Vec<(String, u64)> = Vec::new();
    let out = {
        let mut q = Q {
            eng,
            snap: ctx.snap,
            own: ctx.own,
            all_xids: ctx.all_xids.clone(),
            session: ctx.session,
            role: ctx.role,
            read_only: ctx.read_only,
            depth: 0,
            lock_ids: &mut lock_ids,
            ctes: Vec::new(),
            wctx: None,
            srf_vals: Vec::new(),
            grouping_union: None,
            grouping_frame: Vec::new(),
            priv_scopes: Vec::new(),
            priv_role_override: None,
            hashed_exists: Rc::new(RefCell::new(HashMap::new())),
            immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
            plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
            hashed_in: Rc::new(RefCell::new(Vec::new())),
            pending_updates: None,
            write: Some(qwrite_from_ctx(
                &mut *ctx.writes,
                ctx.write_xid,
                ctx.level,
                ctx.default_toast_compression,
            )),
        };
        run_select(&mut q, select, &[])?
    };
    if !lock_ids.is_empty() {
        acquire_row_locks(eng, ctx.own, &lock_ids)?;
    }
    // Column names: explicit aliases rename positionally.
    let mut columns: Vec<(String, ColType)> = out.columns;
    if !col_aliases.is_empty() {
        if col_aliases.len() != columns.len() {
            return Err(exec_err(
                "42601",
                format!(
                    "table \"{}\" has {} columns available but {} specified",
                    name,
                    columns.len(),
                    col_aliases.len()
                ),
            ));
        }
        for ((n, _), a) in columns.iter_mut().zip(col_aliases.iter()) {
            *n = a.clone();
        }
    }
    // Duplicate names are 42701 — except repeated `?column?`, which
    // Postgres permits for unnamed expression outputs.
    {
        let mut seen = std::collections::HashSet::new();
        for (n, _) in &columns {
            if n != "?column?" && !seen.insert(n) {
                return Err(exec_err(
                    "42701",
                    format!("column \"{}\" specified more than once", n),
                ));
            }
        }
    }
    let ncols = columns.len();
    // v1.97: CTAS output columns keep their named composite type
    // (PG19 records the column type of the query output; a bare
    // Composite ColType without a name failed create validation
    // with a bogus 42704 "<unknown>"). Infer per select item: an
    // explicit cast to a composite type, or a plain column
    // reference to a composite-typed source column.
    let mut composite_types: Vec<Option<String>> = vec![None; ncols];
    if select.items.len() == ncols
        && !select
            .items
            .iter()
            .any(|i| !matches!(i, crate::sql::SelectItem::Expr { .. }))
    {
        for (idx, item) in select.items.iter().enumerate() {
            if let crate::sql::SelectItem::Expr { expr, .. } = item {
                composite_types[idx] = ctas_item_composite(eng, ctx, select, expr);
            }
        }
    }
    // v2.21: CTAS output collations; a folded conflict on a
    // collatable column is the createas.c error (42P22).
    let ctas_collations = {
        let cctx = crate::exec::collate::CollCtx::from_stmt(eng, ctx);
        crate::exec::collate::ctas_output_collations(&cctx, select, &columns)?
    };
    let def = crate::sql::TableDef {
        columns,
        composite_types,
        domain_types: vec![None; ncols],
        enum_types: vec![None; ncols],
        bit_typmods: vec![None; ncols],
        ts_typmods: vec![None; ncols],
        domain_elem: vec![false; ncols],
        not_null: vec![false; ncols],
        nn_local: vec![true; ncols],
        att_local: vec![true; ncols],
        defaults: vec![None; ncols],
        serial: vec![None; ncols],
        compression: vec![None; ncols],
        storage: vec![None; ncols],
        checks: Vec::new(),
        uniques: Vec::new(),
        pkey: None,
        fks: Vec::new(),
        excls: Vec::new(),
        partition: None,
        likes: Vec::new(),
        reloptions: Vec::new(),
        inherits: Vec::new(),
        deferred_not_null: Vec::new(),
        of_type: None,
        gen_cols: vec![None; ncols],
        identity: vec![None; ncols],
        identity_opts: vec![None; ncols],
        unlogged: false,
        // v2.21: CTAS columns take the query's output collations.
        collations: ctas_collations,
        // v2.26: CTAS has no PARTITION OF element list.
        partition_overrides: None,
        typed_elements: Vec::new(),
    };
    // CTAS definitions never carry constraints; the effective def is discarded.
    let _ = create_table_from_def(eng, ctx, name, &def, temp)?;
    // v1.99: default privileges materialize at creation, as for
    // plain CREATE TABLE (PG19).
    if !temp {
        apply_default_acl_for_new_table(eng, ctx, name)?;
    }
    let n = if with_data { out.rows.len() } else { 0 };
    if with_data {
        let mut inserts: Vec<(u64, Row)> = Vec::with_capacity(out.rows.len());
        for row in out.rows {
            inserts.push((eng.alloc_row_id(), row));
        }
        apply_row_inserts(eng, ctx, name, &inserts)?;
        // v2.34: CTAS rows are real inserts for pg_stat (the
        // apply_row_inserts fast path bypasses exec_insert's
        // hooks), and PG counts their extends under the
        // bulkwrite IO context (BAS_BULKWRITE).
        if n > 0 {
            let key = rel_key(&eng.db, ctx.snap, ctx.own, ctx.session, name);
            record_insert(eng, ctx.session, ctx.own, &key, n as i64);
            record_bulkwrite_extends(eng, ctx.session, &key, n as i64);
        }
    }
    Ok(ExecResult::Command {
        tag: format!("SELECT {}", n),
    })
}

/// v0.84: one evaluated indirection step on an INSERT target
/// (index expressions are evaluated once per row).
pub(crate) enum ResolvedIndirection {
    Index(Vec<i64>),
    Field(String),
    /// v2.40: slice chain with evaluated bounds (None = absent).
    Slice(Vec<(Option<i64>, Option<i64>)>),
}

/// v0.84: evaluate the index expressions of an INSERT indirection path.
/// PG19 coerces `A_Indices` to int4 via assignment coercion
/// (`array_index_to_i64`); a NULL subscript is 2202E.
pub(crate) fn resolve_insert_indirection(
    q: &mut Q,
    indir: &[InsertIndirection],
) -> Result<Vec<ResolvedIndirection>, ExecError> {
    let mut out = Vec::with_capacity(indir.len());
    for step in indir {
        match step {
            InsertIndirection::Index(exprs) => {
                let mut idxs = Vec::with_capacity(exprs.len());
                for e in exprs {
                    let v = eval_expr(q, &[], e)?;
                    if matches!(v, Value::Null) {
                        return Err(exec_err(
                            "2202E",
                            "array subscript in assignment must not be null",
                        ));
                    }
                    idxs.push(array_index_to_i64(&v)?);
                }
                out.push(ResolvedIndirection::Index(idxs));
            }
            InsertIndirection::Field(f) => out.push(ResolvedIndirection::Field(f.clone())),
            // v2.40: slice bounds evaluate like index expressions;
            // a NULL provided bound is 22004 (PG19 assignment).
            InsertIndirection::Slice(bounds) => {
                let mut resolved = Vec::with_capacity(bounds.len());
                for (lo, hi) in bounds {
                    let mut pair = (None, None);
                    for (side, e) in [(0usize, lo), (1usize, hi)] {
                        if let Some(e) = e {
                            let v = eval_expr(q, &[], e)?;
                            if matches!(v, Value::Null) {
                                return Err(exec_err(
                                    "22004",
                                    "array subscript in assignment must not be null",
                                ));
                            }
                            let x = array_index_to_i64(&v)?;
                            if side == 0 {
                                pair.0 = Some(x);
                            } else {
                                pair.1 = Some(x);
                            }
                        }
                    }
                    resolved.push(pair);
                }
                out.push(ResolvedIndirection::Slice(resolved));
            }
        }
    }
    Ok(out)
}

/// v0.84: reverse of `ArrayElem::of` — the `ColType` of an array's
/// elements for INSERT indirection recursion. Typmods do not survive
/// the round trip (numeric/Char/Varchar lose (p,s)/n); assignment
/// coercion at the leaf still applies the value-level checks.
pub(crate) fn array_elem_coltype(e: ArrayElem) -> ColType {
    match e {
        ArrayElem::Bool => ColType::Bool,
        ArrayElem::Bytea => ColType::Bytea,
        ArrayElem::Bit => ColType::Bit, // v1.39
        ArrayElem::Tid => ColType::Tid, // v1.40
        ArrayElem::SingleChar => ColType::SingleChar,
        ArrayElem::Name => ColType::Name,
        ArrayElem::SmallInt => ColType::SmallInt,
        ArrayElem::Int => ColType::Int,
        ArrayElem::Text => ColType::Text,
        ArrayElem::Char => ColType::Char(None),
        ArrayElem::Varchar => ColType::Varchar(None),
        ArrayElem::BigInt => ColType::BigInt,
        ArrayElem::Float4 => ColType::Float4,
        ArrayElem::Float => ColType::Float,
        ArrayElem::Date => ColType::Date,
        ArrayElem::Timestamp => ColType::Timestamp,
        ArrayElem::Timestamptz => ColType::Timestamptz,
        ArrayElem::Time => ColType::Time,         // v1.86
        ArrayElem::TimeTz => ColType::TimeTz,     // v1.86
        ArrayElem::Interval => ColType::Interval, // v1.86
        ArrayElem::Numeric => ColType::Numeric(None),
        ArrayElem::Uuid => ColType::Uuid,
        ArrayElem::Regclass => ColType::Regclass,
        ArrayElem::Json => ColType::Json,
        ArrayElem::Record => ColType::Composite,
        ArrayElem::PgLsn => ColType::PgLsn,
        ArrayElem::Xid => ColType::Xid,
        ArrayElem::TsVector => ColType::TsVector, // v1.94
        ArrayElem::TsQuery => ColType::TsQuery,   // v1.94
        ArrayElem::Xml => ColType::Xml,           // v2.42
    }
}

/// v0.84: walk an INSERT indirection path from the column type to the
/// leaf target type. PG19 coerces the assigned value to the type at the
/// END of the indirection (`transformAssignedExpr`), so the row builder
/// coerces to this leaf type before the structural assignment.
/// Returns the leaf `ColType` plus the composite type name when the leaf
/// is (or is an array of) a named composite.
pub(crate) fn insert_leaf_type(
    eng: &Engine,
    ctype: &ColType,
    composite: Option<&str>,
    indir: &[InsertIndirection],
    col_name: &str,
    table: &str,
) -> Result<(ColType, Option<String>), ExecError> {
    let mut ct = ctype.clone();
    let mut comp = composite.map(|s| s.to_string());
    for step in indir {
        match step {
            InsertIndirection::Index(_) => match ct {
                ColType::Array(e) => {
                    if e != ArrayElem::Record {
                        comp = None;
                    }
                    ct = array_elem_coltype(e);
                }
                _ => {
                    return Err(exec_err(
                        "42804",
                        format!(
                            "column \"{}\" of relation \"{}\" cannot be subscripted",
                            col_name, table
                        ),
                    ));
                }
            },
            InsertIndirection::Field(fname) => {
                let tname = match ct {
                    ColType::Composite => comp.clone(),
                    _ => None,
                }
                .ok_or_else(|| {
                    exec_err(
                        "42804",
                        format!(
                            "column \"{}\" of relation \"{}\" is not a composite type",
                            col_name, table
                        ),
                    )
                })?;
                let fields = eng
                    .db
                    .types
                    .get(&tname)
                    .and_then(|st| st.composite.clone())
                    .ok_or_else(|| {
                        exec_err("42704", format!("type \"{}\" does not exist", tname))
                    })?;
                let (_, ftype, nested) =
                    fields.iter().find(|(n, _, _)| n == fname).ok_or_else(|| {
                        exec_err(
                            "42703",
                            format!("column \"{}\" of type \"{}\" does not exist", fname, tname),
                        )
                    })?;
                ct = ftype.clone();
                comp = nested.clone();
            }
            // v2.40: a slice step's leaf is the array type itself —
            // the assigned value coerces to the (sub)array type and
            // array_set_slice consumes it whole.
            InsertIndirection::Slice(_) => {}
        }
    }
    Ok((ct, comp))
}

/// v0.84: execute PG19 `transformAssignmentIndirection` — assign `val`
/// into `base` following `steps`. `base` is the column value accumulated
/// so far: `Value::Null` for a fresh INSERT row, because PG19 builds the
/// new column value from a NULL constant of the column type
/// (parse_target.c `transformAssignedExpr`), not from any existing
/// tuple. `val` is already coerced to the leaf type. Only 1-D array
/// expansion is supported; deeper shapes are an honest 0A000.
pub(crate) fn assign_insert_indirection(
    eng: &Engine,
    base: Value,
    steps: &[ResolvedIndirection],
    val: Value,
    ctype: &ColType,
    composite: Option<&str>,
    col_name: &str,
) -> Result<Value, ExecError> {
    let Some((first, rest)) = steps.split_first() else {
        return Ok(val);
    };
    match first {
        // v2.40: slice assignment on the (NULL) base — PG19
        // array_set_slice via the shared evaluator. Further
        // indirection after a slice is not supported.
        ResolvedIndirection::Slice(bounds) => {
            if !rest.is_empty() {
                return Err(exec_err(
                    "0A000",
                    "indirection after a slice in INSERT target is not supported yet",
                ));
            }
            let elem = match ctype {
                ColType::Array(e) => *e,
                _ => {
                    return Err(exec_err(
                        "42804",
                        format!("cannot subscript type {}", ctype.sql_name()),
                    ));
                }
            };
            eval_array_slice_assign(&base, bounds, &val, elem)
        }
        ResolvedIndirection::Index(idxs) => {
            let elem = match ctype {
                ColType::Array(e) => *e,
                _ => {
                    return Err(exec_err(
                        "42804",
                        format!("cannot subscript type {}", ctype.sql_name()),
                    ));
                }
            };
            if idxs.len() != 1 {
                return Err(exec_err(
                    "0A000",
                    "multi-dimensional subscript in INSERT target is not supported yet",
                ));
            }
            let mut arr = match base {
                Value::Null => ArrayVal {
                    elem,
                    dims: Vec::new(),
                    lower: Vec::new(),
                    elems: Vec::new(),
                },
                Value::Array(a) => *a,
                _ => {
                    return Err(exec_err(
                        "42804",
                        format!("cannot subscript type {}", base.type_name()),
                    ));
                }
            };
            // PG19 `array_set_element` bound expansion for 1-D arrays
            // (arbitrary lower bounds allowed, gaps fill with NULL).
            let idx = idxs[0];
            if arr.dims.is_empty() {
                arr.dims.push(1);
                arr.lower.push(idx as i32);
                arr.elems.push(Value::Null);
            } else {
                if arr.dims.len() != 1 {
                    return Err(exec_err(
                        "0A000",
                        "multi-dimensional array assignment in INSERT target is not supported yet",
                    ));
                }
                let l = arr.lower[0] as i64;
                let n = arr.dims[0] as i64;
                if idx < l {
                    let prepend = (l - idx) as usize;
                    let mut grown = Vec::with_capacity(arr.elems.len() + prepend);
                    grown.extend(std::iter::repeat(Value::Null).take(prepend));
                    grown.extend(arr.elems.drain(..));
                    arr.elems = grown;
                    arr.lower[0] = idx as i32;
                    arr.dims[0] += prepend as i32;
                } else if idx >= l + n {
                    let append = (idx - l - n + 1) as usize;
                    arr.elems
                        .extend(std::iter::repeat(Value::Null).take(append));
                    arr.dims[0] += append as i32;
                }
            }
            let pos = (idx - arr.lower[0] as i64) as usize;
            let elem_ct = array_elem_coltype(elem);
            let elem_comp = if elem == ArrayElem::Record {
                composite
            } else {
                None
            };
            let cur_elem = std::mem::replace(&mut arr.elems[pos], Value::Null);
            arr.elems[pos] =
                assign_insert_indirection(eng, cur_elem, rest, val, &elem_ct, elem_comp, col_name)?;
            Ok(Value::Array(Box::new(arr)))
        }
        ResolvedIndirection::Field(fname) => {
            let tname = match ctype {
                ColType::Composite => composite,
                _ => None,
            }
            .ok_or_else(|| {
                exec_err(
                    "42804",
                    format!(
                        "cannot access field of non-composite type {}",
                        ctype.sql_name()
                    ),
                )
            })?;
            let fields = eng
                .db
                .types
                .get(tname)
                .and_then(|st| st.composite.clone())
                .ok_or_else(|| exec_err("42704", format!("type \"{}\" does not exist", tname)))?;
            let (ftype, nested) = fields
                .iter()
                .find(|(n, _, _)| n == fname)
                .map(|(_, t, n)| (t.clone(), n.clone()))
                .ok_or_else(|| {
                    exec_err(
                        "42703",
                        format!("column \"{}\" of type \"{}\" does not exist", fname, tname),
                    )
                })?;
            let mut rec = match base {
                Value::Null => fields
                    .iter()
                    .map(|(n, _, _)| (n.clone(), Value::Null))
                    .collect::<Vec<_>>(),
                Value::Record(r) => r,
                _ => {
                    return Err(exec_err(
                        "42804",
                        format!("cannot access field of type {}", base.type_name()),
                    ));
                }
            };
            let ri = rec.iter().position(|(n, _)| n == fname).ok_or_else(|| {
                exec_err(
                    "42703",
                    format!("column \"{}\" of type \"{}\" does not exist", fname, tname),
                )
            })?;
            let cur = std::mem::replace(&mut rec[ri].1, Value::Null);
            rec[ri].1 = assign_insert_indirection(
                eng,
                cur,
                rest,
                val,
                &ftype,
                nested.as_deref(),
                col_name,
            )?;
            Ok(Value::Record(rec))
        }
    }
}

// ---------------------------------------------------------------------------
// v2.14: INSTEAD OF triggers on views (PG19 nodeModifyTable.c
// ExecIRInsertTriggers / ExecIRUpdateTriggers / ExecIRDeleteTriggers).
// DML on a view with INSTEAD OF row triggers fires the trigger once
// per proposed/affected view row instead of touching storage; the
// trigger's returned row (NEW for INSERT/UPDATE, OLD for DELETE)
// counts toward the command tag and feeds RETURNING, and a NULL
// return skips the row.
// ---------------------------------------------------------------------------

/// The view's INSTEAD OF triggers for one event (enabled only).
pub(crate) fn instead_triggers_for(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &str,
    event: u8,
) -> Vec<TriggerDef> {
    crate::exec::views::view_triggers(eng, ctx, view)
        .into_iter()
        .filter(|tr| {
            tr.timing == TriggerTiming::InsteadOf
                && tr.for_each_row
                && tr.fires()
                && (tr.events & event) != 0
        })
        .collect()
}

/// The view's output columns (name, type), with CREATE VIEW column
/// aliases applied.
pub(crate) fn view_columns_of(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &str,
) -> Result<Vec<(String, ColType)>, ExecError> {
    let v = eng
        .db
        .find_view(view, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", view)))?
        .clone();
    let stmt = crate::sql::parse_statement(&v.query).map_err(sql_err)?;
    let sel = match stmt {
        Stmt::Select(s) => s,
        _ => return Err(exec_err("XX000", "view query is not a SELECT".to_string())),
    };
    let mut cols = describe_select(eng, ctx.snap, ctx.own, ctx.session, &sel, &[], &[])?;
    for (i, a) in v.col_aliases.iter().enumerate() {
        if i < cols.len() {
            cols[i].0 = a.clone();
        }
    }
    Ok(cols)
}

/// All rows of a view (its query evaluated in this statement).
pub(crate) fn view_scan_all(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
) -> Result<Vec<Row>, ExecError> {
    let v = eng
        .db
        .find_view(view, ctx.snap, ctx.own)
        .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", view)))?
        .clone();
    let stmt = crate::sql::parse_statement(&v.query).map_err(sql_err)?;
    let sel = match stmt {
        Stmt::Select(s) => s,
        _ => return Err(exec_err("XX000", "view query is not a SELECT".to_string())),
    };
    let mut lock_ids = Vec::new();
    let mut q = Q {
        eng: &mut *eng,
        snap: ctx.snap,
        own: ctx.own,
        all_xids: ctx.all_xids.clone(),
        session: ctx.session,
        role: ctx.role,
        read_only: true,
        depth: 0,
        lock_ids: &mut lock_ids,
        ctes: Vec::new(),
        wctx: None,
        srf_vals: Vec::new(),
        grouping_union: None,
        grouping_frame: Vec::new(),
        priv_scopes: Vec::new(),
        priv_role_override: None,
        hashed_exists: Rc::new(RefCell::new(HashMap::new())),
        immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
        hashed_in: Rc::new(RefCell::new(Vec::new())),
        pending_updates: None,
        write: None,
    };
    let out = run_select(&mut q, &sel, &[])?;
    Ok(out.rows)
}

/// Fire one INSTEAD OF trigger for one row pair.
pub(crate) fn fire_instead_of_trigger(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    cols: &[(String, ColType)],
    tr: &TriggerDef,
    event: u8,
    new_row: Option<&[Value]>,
    old_row: Option<&[Value]>,
) -> Result<Option<Vec<Value>>, ExecError> {
    let fdef = find_function_by_signature(eng, &tr.function, &[]).ok_or_else(|| {
        exec_err(
            "42883",
            format!("function {}() does not exist", tr.function),
        )
    })?;
    let body = parse_trigger_body(&fdef.body).map_err(|e| {
        exec_err(
            e.code,
            format!("invalid trigger function body: {}", e.message),
        )
    })?;
    let tctx = TrigCtx {
        name: tr.name.clone(),
        table: view.to_string(),
        timing: tr.timing,
        event,
        args: tr.args.clone(),
        relid: 0,
        for_each_row: true,
    };
    exec_trigger_body(eng, ctx, &tctx, cols, new_row, old_row, &body)
}

/// Fire the INSTEAD OF trigger chain for one row pair; the row
/// threads through each trigger (PG fires them in name order —
/// creation order here, as elsewhere in this engine).
pub(crate) fn fire_instead_chain(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    cols: &[(String, ColType)],
    defs: &[TriggerDef],
    event: u8,
    new_row: Option<Vec<Value>>,
    old_row: Option<Vec<Value>>,
) -> Result<Option<Vec<Value>>, ExecError> {
    let mut cur_new = new_row;
    let mut cur_old = old_row;
    for tr in defs {
        let r = fire_instead_of_trigger(
            eng,
            ctx,
            view,
            cols,
            tr,
            event,
            cur_new.as_deref(),
            cur_old.as_deref(),
        )?;
        match r {
            None => return Ok(None),
            Some(row) => {
                if event == trig_event::DELETE {
                    cur_old = Some(row);
                } else {
                    cur_new = Some(row);
                }
            }
        }
    }
    if event == trig_event::DELETE {
        Ok(cur_old)
    } else {
        Ok(cur_new)
    }
}

/// QCols for a view's columns (RETURNING / WHERE evaluation scope).
fn view_qcols(view: &str, cols: &[(String, ColType)]) -> Vec<QCol> {
    cols.iter()
        .enumerate()
        .map(|(i, (n, ty))| QCol {
            qual: view.to_string(),
            name: n.clone(),
            ty: *ty,
            hidden: false,
            src_ord: i as u32,
        })
        .collect()
}

/// Evaluate a DML expression (WHERE / SET / RETURNING) over one
/// view row.
fn eval_over_view_row(
    eng: &mut Engine,
    ctx: &StmtCtx,
    view: &str,
    cols: &[(String, ColType)],
    row: &[Value],
    expr: &Expr,
) -> Result<Value, ExecError> {
    let qc = view_qcols(view, cols);
    let prov = vec![RowProv {
        qual: view.to_string(),
        table: view.to_string(),
        row_id: u64::MAX,
    }];
    eval_dml_expr(
        eng,
        ctx.snap,
        ctx.own,
        ctx.session,
        ctx.role,
        &[(&qc, row)],
        Some(&prov),
        expr,
        &[],
        None,
        None,
    )
}

/// The RETURNING projection over one view row.
fn returning_over_view_row(
    eng: &mut Engine,
    ctx: &StmtCtx,
    view: &str,
    cols: &[(String, ColType)],
    row: &[Value],
    returning: &[SelectItem],
) -> Result<Vec<Value>, ExecError> {
    let qc = view_qcols(view, cols);
    let prov = vec![RowProv {
        qual: view.to_string(),
        table: view.to_string(),
        row_id: u64::MAX,
    }];
    project_returning(
        eng,
        ctx.snap,
        ctx.own,
        ctx.session,
        ctx.role,
        &[(&qc, row)],
        &prov,
        returning,
        &[],
        None,
    )
}

/// RETURNING output columns for a view DML, plus the RETURNING
/// list with Star/AllOf expanded to plain column expressions
/// v2.14: WITH CHECK OPTION enforcement for INSTEAD OF view DML
/// (PG19 ExecWithCheckOptions runs before the row is accepted):
/// when the target view carries a check option, the row produced
/// by the trigger chain must satisfy the view query's WHERE.
/// Only the view's own qual is evaluated (LOCAL semantics; the
/// stored flag does not record cascaded-ness).
pub(crate) fn enforce_view_check_option(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    cols: &[(String, ColType)],
    row: &[Value],
) -> Result<(), ExecError> {
    let has_check = eng
        .db
        .find_view(view, ctx.snap, ctx.own)
        .map(|v| v.check_option.present())
        .unwrap_or(false);
    if !has_check {
        return Ok(());
    }
    let query = eng
        .db
        .find_view(view, ctx.snap, ctx.own)
        .map(|v| v.query.clone())
        .unwrap_or_default();
    let stmt = crate::sql::parse_statement(&query).map_err(sql_err)?;
    let Stmt::Select(sel) = stmt else {
        return Ok(());
    };
    let Some(w) = &sel.where_ else {
        return Ok(());
    };
    let v = eval_over_view_row(eng, ctx, view, cols, &Row::new(row.to_vec()), w)?;
    if v != Value::Bool(true) {
        return Err(exec_err(
            "44000",
            format!("new row violates check option for view \"{}\"", view),
        ));
    }
    Ok(())
}

/// (project_returning only evaluates Expr items).
fn view_returning_cols(
    eng: &Engine,
    ctx: &StmtCtx,
    view: &str,
    cols: &[(String, ColType)],
    returning: &[SelectItem],
) -> (Vec<(String, ColType)>, Vec<SelectItem>) {
    if returning.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut expanded: Vec<SelectItem> = Vec::new();
    for item in returning {
        match item {
            SelectItem::All => {
                for (n, _) in cols {
                    expanded.push(SelectItem::Expr {
                        expr: Expr::Column {
                            table: Some(view.to_string()),
                            name: n.clone(),
                        },
                        alias: None,
                    });
                }
            }
            SelectItem::AllOf(q) if q == view => {
                for (n, _) in cols {
                    expanded.push(SelectItem::Expr {
                        expr: Expr::Column {
                            table: Some(view.to_string()),
                            name: n.clone(),
                        },
                        alias: None,
                    });
                }
            }
            other => expanded.push(other.clone()),
        }
    }
    let qc = view_qcols(view, cols);
    let refs: Vec<&[QCol]> = vec![&qc];
    let mut out = Vec::new();
    for item in &expanded {
        if let SelectItem::Expr { expr, alias } = item {
            let ty = expr_type(eng, ctx.snap, ctx.own, ctx.session, &refs, &[], &[], expr)
                .unwrap_or(ColType::Text);
            let name = alias.clone().unwrap_or_else(|| expr_col_name(expr));
            out.push((name, ty));
        }
    }
    (out, expanded)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_insert_into_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    columns: &Option<Vec<InsertTarget>>,
    rows: &[Vec<InsertValue>],
    select: &Option<SelectStmt>,
    with: &[CteDef],
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    // v2.65: restrict_nonsystem_relation_kind covers DML on
    // views too (rewriteHandler checks every RTE kind).
    crate::exec::views::check_view_access_restricted(view)?;
    let defs = instead_triggers_for(eng, ctx, view, trig_event::INSERT);
    let cols = view_columns_of(eng, ctx, view)?;
    // v2.68 (Cluster D): PG19 rewriteHandler.c — for trigger-
    // (and rule-) updatable views, every DEFAULT item is replaced
    // by the VIEW's default, or explicitly NULL when the view has
    // none; omitted columns likewise take the view default or
    // NULL. Base-table defaults must NOT leak into the NEW row
    // handed to INSTEAD OF triggers.
    let vdefs: Vec<Option<DefaultExpr>> = {
        let mut d = eng
            .db
            .find_view(view, ctx.snap, ctx.own)
            .map(|v| v.col_defaults.clone())
            .unwrap_or_default();
        d.resize(cols.len(), None);
        d
    };
    // Build the proposed rows against the view's columns.
    let mut proposed: Vec<Vec<Value>> = Vec::new();
    if let Some(sel) = select {
        let mut lock_ids = Vec::new();
        let mut q = Q {
            eng: &mut *eng,
            snap: ctx.snap,
            own: ctx.own,
            all_xids: ctx.all_xids.clone(),
            session: ctx.session,
            role: ctx.role,
            read_only: false,
            depth: 0,
            lock_ids: &mut lock_ids,
            ctes: Vec::new(),
            wctx: None,
            srf_vals: Vec::new(),
            grouping_union: None,
            grouping_frame: Vec::new(),
            priv_scopes: Vec::new(),
            priv_role_override: None,
            hashed_exists: Rc::new(RefCell::new(HashMap::new())),
            immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
            plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
            hashed_in: Rc::new(RefCell::new(Vec::new())),
            pending_updates: None,
            write: Some(qwrite_from_ctx(
                &mut *ctx.writes,
                ctx.write_xid,
                ctx.level,
                ctx.default_toast_compression,
            )),
        };
        let _ = with;
        let out = run_select(&mut q, sel, &[])?;
        for r in out.rows {
            let mut vals: Vec<Value> = r[..].to_vec();
            let given = vals.len();
            vals.resize(cols.len(), Value::Null);
            // Columns past the SELECT's arity are omitted: view
            // default or NULL (Cluster D).
            for (ci, d) in vdefs.iter().enumerate().skip(given) {
                if let Some(d) = d {
                    let (cname, ctype) = &cols[ci];
                    vals[ci] = eval_default(
                        &mut *q.eng,
                        ctx.snap,
                        ctx.own,
                        ctx.session,
                        ctx.role,
                        d,
                        ctype,
                        cname,
                    )?;
                }
            }
            proposed.push(vals);
        }
    } else {
        // Target positions (explicit list or positional).
        let targets: Vec<usize> = match columns {
            Some(tgts) => {
                let mut v = Vec::with_capacity(tgts.len());
                for t in tgts {
                    let idx = cols.iter().position(|(c, _)| c == &t.name).ok_or_else(|| {
                        exec_err(
                            "42703",
                            format!(
                                "column \"{}\" of relation \"{}\" does not exist",
                                t.name, view
                            ),
                        )
                    })?;
                    v.push(idx);
                }
                v
            }
            None => (0..cols.len()).collect(),
        };
        let mut lock_ids = Vec::new();
        let mut q = Q {
            eng: &mut *eng,
            snap: ctx.snap,
            own: ctx.own,
            all_xids: ctx.all_xids.clone(),
            session: ctx.session,
            role: ctx.role,
            read_only: false,
            depth: 0,
            lock_ids: &mut lock_ids,
            ctes: Vec::new(),
            wctx: None,
            srf_vals: Vec::new(),
            grouping_union: None,
            grouping_frame: Vec::new(),
            priv_scopes: Vec::new(),
            priv_role_override: None,
            hashed_exists: Rc::new(RefCell::new(HashMap::new())),
            immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
            plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
            hashed_in: Rc::new(RefCell::new(Vec::new())),
            pending_updates: None,
            write: None,
        };
        for row in rows {
            if row.len() > targets.len() {
                return Err(exec_err(
                    "42601",
                    "INSERT has more expressions than target columns".to_string(),
                ));
            }
            let mut vals = vec![Value::Null; cols.len()];
            let mut explicit = vec![false; cols.len()];
            for (v, &ci) in row.iter().zip(targets.iter()) {
                let (_, ctype) = &cols[ci];
                explicit[ci] = true;
                vals[ci] = match v {
                    InsertValue::Lit(l) => coerce_literal(l, ctype, &cols[ci].0)?,
                    InsertValue::Param(n) => {
                        return Err(exec_err("42P02", format!("there is no parameter ${}", n)));
                    }
                    InsertValue::Expr(e) => {
                        let val = eval_expr(&mut q, &[], e)?;
                        coerce_value(val, ctype, &cols[ci].0)?
                    }
                    // Cluster D: explicit DEFAULT reads the VIEW
                    // default, or NULL — never the base default.
                    InsertValue::Default => match &vdefs[ci] {
                        Some(d) => {
                            let d = d.clone();
                            eval_default(
                                &mut *q.eng,
                                ctx.snap,
                                ctx.own,
                                ctx.session,
                                ctx.role,
                                &d,
                                ctype,
                                &cols[ci].0,
                            )?
                        }
                        None => Value::Null,
                    },
                };
            }
            // Cluster D: omitted columns take the view default.
            for (ci, d) in vdefs.iter().enumerate() {
                if !explicit[ci] {
                    if let Some(d) = d {
                        let (cname, ctype) = &cols[ci];
                        vals[ci] = eval_default(
                            &mut *q.eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            d,
                            ctype,
                            cname,
                        )?;
                    }
                }
            }
            proposed.push(vals);
        }
    }
    let (rcols, returning_x) = view_returning_cols(eng, ctx, view, &cols, returning);
    let mut out_rows: Vec<Row> = Vec::new();
    let mut count = 0usize;
    for vals in proposed {
        let r = fire_instead_chain(
            eng,
            ctx,
            view,
            &cols,
            &defs,
            trig_event::INSERT,
            Some(vals),
            None,
        )?;
        if let Some(final_row) = r {
            enforce_view_check_option(eng, ctx, view, &cols, &final_row)?;
            count += 1;
            if !returning.is_empty() {
                let vals =
                    returning_over_view_row(eng, ctx, view, &cols, &final_row, &returning_x)?;
                out_rows.push(Row::new(vals));
            }
        }
    }
    Ok(ExecResult::Dml {
        tag: format!("INSERT 0 {}", count),
        columns: rcols,
        rows: out_rows,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_update_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    sets: &[(String, Expr)],
    from: &[FromItem],
    where_: &Option<Expr>,
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    // v2.65: restrict_nonsystem_relation_kind covers DML on views.
    crate::exec::views::check_view_access_restricted(view)?;
    if !from.is_empty() {
        return Err(exec_err(
            "0A000",
            "UPDATE on a view with INSTEAD OF triggers does not support FROM yet".to_string(),
        ));
    }
    let defs = instead_triggers_for(eng, ctx, view, trig_event::UPDATE);
    let cols = view_columns_of(eng, ctx, view)?;
    let all = view_scan_all(eng, ctx, view)?;
    let (rcols, returning_x) = view_returning_cols(eng, ctx, view, &cols, returning);
    let mut out_rows: Vec<Row> = Vec::new();
    let mut count = 0usize;
    for row in all {
        let old: Vec<Value> = row[..].to_vec();
        if let Some(w) = where_ {
            let v = eval_over_view_row(eng, ctx, view, &cols, &old, w)?;
            if !matches!(v, Value::Bool(true)) {
                continue;
            }
        }
        let mut new = old.clone();
        for (cname, e) in sets {
            let idx = cols.iter().position(|(c, _)| c == cname).ok_or_else(|| {
                exec_err(
                    "42703",
                    format!(
                        "column \"{}\" of relation \"{}\" does not exist",
                        cname, view
                    ),
                )
            })?;
            let v = eval_over_view_row(eng, ctx, view, &cols, &old, e)?;
            new[idx] = coerce_value(v, &cols[idx].1, cname)?;
        }
        let r = fire_instead_chain(
            eng,
            ctx,
            view,
            &cols,
            &defs,
            trig_event::UPDATE,
            Some(new),
            Some(old),
        )?;
        if let Some(final_row) = r {
            enforce_view_check_option(eng, ctx, view, &cols, &final_row)?;
            count += 1;
            if !returning.is_empty() {
                let vals =
                    returning_over_view_row(eng, ctx, view, &cols, &final_row, &returning_x)?;
                out_rows.push(Row::new(vals));
            }
        }
    }
    Ok(ExecResult::Dml {
        tag: format!("UPDATE {}", count),
        columns: rcols,
        rows: out_rows,
    })
}

pub(crate) fn exec_delete_view(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    view: &str,
    using: &[FromItem],
    where_: &Option<Expr>,
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    // v2.65: restrict_nonsystem_relation_kind covers DML on views.
    crate::exec::views::check_view_access_restricted(view)?;
    if !using.is_empty() {
        return Err(exec_err(
            "0A000",
            "DELETE on a view with INSTEAD OF triggers does not support USING yet".to_string(),
        ));
    }
    let defs = instead_triggers_for(eng, ctx, view, trig_event::DELETE);
    let cols = view_columns_of(eng, ctx, view)?;
    let all = view_scan_all(eng, ctx, view)?;
    let (rcols, returning_x) = view_returning_cols(eng, ctx, view, &cols, returning);
    let mut out_rows: Vec<Row> = Vec::new();
    let mut count = 0usize;
    for row in all {
        let old: Vec<Value> = row[..].to_vec();
        if let Some(w) = where_ {
            let v = eval_over_view_row(eng, ctx, view, &cols, &old, w)?;
            if !matches!(v, Value::Bool(true)) {
                continue;
            }
        }
        let r = fire_instead_chain(
            eng,
            ctx,
            view,
            &cols,
            &defs,
            trig_event::DELETE,
            None,
            Some(old),
        )?;
        if let Some(final_row) = r {
            enforce_view_check_option(eng, ctx, view, &cols, &final_row)?;
            count += 1;
            if !returning.is_empty() {
                let vals =
                    returning_over_view_row(eng, ctx, view, &cols, &final_row, &returning_x)?;
                out_rows.push(Row::new(vals));
            }
        }
    }
    Ok(ExecResult::Dml {
        tag: format!("DELETE {}", count),
        columns: rcols,
        rows: out_rows,
    })
}

/// v2.19: INSERT entry point — the CREATE RULE layer (exec/rules.rs)
/// gets first refusal; with no enabled INSERT rules the statement
/// runs through `exec_insert_inner` untouched.
#[allow(clippy::too_many_arguments)]
/// v2.28: is this SET-clause expression the bare `DEFAULT` keyword?
/// The expression parser leaves DEFAULT as an unqualified column
/// reference named "default" (no Expr variant exists for it).
pub(crate) fn is_bare_default_expr(e: &Expr) -> bool {
    matches!(e, Expr::Column { table: None, name } if name == "default")
}

/// v2.34: pg_stat counting helpers — the wrappers below count
/// completed DML from the ExecResult tag (PG19 pgstat counts at
/// executor end; partitioned parents are skipped here because PG
/// attributes the counts to the leaf relations).
fn pgstat_dml_count(res: &ExecResult) -> i64 {
    let tag = match res {
        ExecResult::Dml { tag, .. } => tag,
        ExecResult::Command { tag } => tag,
        _ => return 0,
    };
    tag.rsplit(' ')
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
}

fn pgstat_count_key(eng: &Engine, ctx: &StmtCtx, table: &str) -> Option<String> {
    let t = eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)?;
    if t.partition
        .as_ref()
        .is_some_and(|p| p.is_partitioned && !p.children.is_empty())
    {
        return None;
    }
    Some(rel_key(&eng.db, ctx.snap, ctx.own, ctx.session, table))
}

pub(crate) fn exec_insert(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    // v2.43: INSERT target alias (qualifier for DO UPDATE scopes).
    alias: &Option<String>,
    // v2.28: OVERRIDING {SYSTEM|USER} VALUE (None / b's' / b'u').
    overriding: Option<u8>,
    columns: &Option<Vec<InsertTarget>>,
    rows: &[Vec<InsertValue>],
    select: &Option<SelectStmt>,
    with: &[CteDef],
    on_conflict: &Option<OnConflict>,
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    let out = match crate::exec::rules::try_fire_insert(
        eng,
        ctx,
        table,
        alias,
        overriding,
        columns,
        rows,
        select,
        with,
        on_conflict,
        returning,
    ) {
        Some(r) => r,
        None => exec_insert_inner(
            eng,
            ctx,
            table,
            alias,
            overriding,
            columns,
            rows,
            select,
            with,
            on_conflict,
            returning,
        ),
    };
    if let Ok(res) = &out {
        let n = pgstat_dml_count(res);
        if n > 0 {
            if let Some(key) = pgstat_count_key(eng, ctx, table) {
                record_insert(eng, ctx.session, ctx.own, &key, n);
            }
        }
    }
    out
}

pub(crate) fn exec_insert_inner(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    // v2.43: INSERT target alias.
    alias: &Option<String>,
    // v2.28: OVERRIDING {SYSTEM|USER} VALUE (None / b's' / b'u').
    overriding: Option<u8>,
    columns: &Option<Vec<InsertTarget>>,
    rows: &[Vec<InsertValue>],
    select: &Option<SelectStmt>,
    with: &[CteDef],
    on_conflict: &Option<OnConflict>,
    returning: &[SelectItem],
) -> Result<ExecResult, ExecError> {
    // v2.36: DML on a foreign table reaches the wrapper (55000
    // for the handler-less wrappers modeled here).
    if let Some(e) = foreign_scan_error(&eng.db, table) {
        return Err(e);
    }
    // v2.65: restrict_nonsystem_relation_kind applies to every
    // view target (INSTEAD-trigger and auto-updatable alike).
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && eng.db.find_view(table, ctx.snap, ctx.own).is_some()
    {
        crate::exec::views::check_view_access_restricted(table)?;
    }
    // v2.14: INSERT into a view with INSTEAD OF triggers.
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && !instead_triggers_for(eng, ctx, table, trig_event::INSERT).is_empty()
    {
        return exec_insert_into_view(eng, ctx, table, columns, rows, select, with, returning);
    }
    // v2.18: INSERT into an auto-updatable view (rewrite onto the
    // base relation; see exec/viewdml.rs).
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && is_plain_view(eng, ctx, table)
    {
        return exec_insert_auto_view(
            eng,
            ctx,
            table,
            overriding,
            columns,
            rows,
            select,
            with,
            on_conflict,
            returning,
        );
    }
    // v0.11: INSERT needs INSERT privilege on the table — or, with an
    // explicit column list, on each listed column (like PostgreSQL).
    // v0.84: privilege checks apply to the root column of each target
    // (PG checks the column, not the indirection path).
    if let Some(targets) = columns {
        let names: Vec<String> = targets.iter().map(|t| t.name.clone()).collect();
        require_column_privs(
            eng,
            ctx,
            table,
            &names,
            crate::storage::PRIV_INSERT,
            "INSERT",
        )?;
    } else {
        require_table_priv(eng, ctx, table, crate::storage::PRIV_INSERT, "INSERT")?;
    }
    // v2.02: ON CONFLICT DO UPDATE also runs the replica-identity
    // guard as an UPDATE (PG19 CheckValidResultRel). Partitioned
    // targets are skipped inside the guard (leaf conflict checks are
    // held back; see hidden_files/v202/scope.md).
    if let Some(oc) = on_conflict {
        if matches!(oc.action, crate::sql::ConflictAction::DoUpdate { .. }) {
            check_replica_identity_for(eng, ctx, table, true)?;
        }
    }
    // v1.96: ON CONFLICT privilege checks (PG19 aclchk for
    // ModifyTable): DO UPDATE needs UPDATE on its SET columns;
    // the inference (arbiter) columns, SET/WHERE expression reads,
    // EXCLUDED.* reads and RETURNING columns all need SELECT;
    // DO SELECT FOR UPDATE needs an updatable column.
    if let Some(oc) = on_conflict {
        let mut exprs: Vec<&Expr> = Vec::new();
        // RETURNING expressions read the affected row.
        let returning_exprs: Vec<&Expr> = returning
            .iter()
            .filter_map(|i| match i {
                crate::sql::SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            })
            .collect();
        match &oc.action {
            crate::sql::ConflictAction::DoUpdate { sets, where_ } => {
                require_column_privs(
                    eng,
                    ctx,
                    table,
                    &sets.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
                    crate::storage::PRIV_UPDATE,
                    "UPDATE",
                )?;
                exprs.extend(sets.iter().map(|(_, e)| e));
                if let Some(w) = where_ {
                    exprs.push(w);
                }
                exprs.extend(returning_exprs.iter().copied());
            }
            crate::sql::ConflictAction::DoSelect {
                where_, for_update, ..
            } => {
                // v1.96 finishing pass: PG19 analyze.c — DO SELECT
                // requires a RETURNING clause (42601), unconditionally.
                if returning.is_empty() {
                    return Err(exec_err(
                        "42601",
                        "ON CONFLICT DO SELECT requires a RETURNING clause",
                    ));
                }
                if *for_update && !ctx.privs_suppressed {
                    // PG19: DO SELECT FOR UPDATE requires UPDATE on
                    // the table or on at least one column. (Skipped
                    // for translated view DML: the caller was checked
                    // against the VIEW by the view privilege walk.)
                    let t = eng
                        .db
                        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session);
                    let ok = match t {
                        Some(t) => {
                            let closure =
                                crate::storage::role_closure(&eng.db, ctx.role, ctx.snap, ctx.own);
                            crate::storage::table_privs_in(
                                &eng.db, ctx.role, t, &closure, ctx.snap, ctx.own,
                            ) & crate::storage::PRIV_UPDATE
                                == crate::storage::PRIV_UPDATE
                                || t.columns.iter().any(|(cn, _)| {
                                    crate::storage::column_privs_in(
                                        &eng.db, ctx.role, t, cn, &closure, ctx.snap, ctx.own,
                                    ) & crate::storage::PRIV_UPDATE
                                        == crate::storage::PRIV_UPDATE
                                })
                        }
                        None => false,
                    };
                    if !ok {
                        return Err(exec_err(
                            "42501",
                            format!(
                                "permission denied for table \"{}\"",
                                table.rsplit('.').next().unwrap_or(table)
                            ),
                        ));
                    }
                }
                if let Some(w) = where_ {
                    exprs.push(w);
                }
                exprs.extend(returning_exprs.iter().copied());
            }
            crate::sql::ConflictAction::DoNothing => {}
        }
        // The arbiter columns themselves are read by DO UPDATE
        // (inference requires SELECT, PG19).
        let mut arbiter_refs: Vec<Expr> = Vec::new();
        if matches!(oc.action, crate::sql::ConflictAction::DoUpdate { .. }) {
            let arbiter_cols: Vec<String> = match &oc.arbiter {
                crate::sql::ConflictArbiter::Columns(cols) => cols
                    .iter()
                    .filter_map(|e| arbiter_elem_bare_name(&e.key).map(str::to_string))
                    .collect(),
                crate::sql::ConflictArbiter::Constraint(cname) => eng
                    .db
                    .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                    .map(|t| {
                        t.uniques
                            .iter()
                            .chain(t.pkey.iter())
                            .find(|u| &u.name == cname)
                            .map(|u| u.cols.clone())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default(),
                crate::sql::ConflictArbiter::None => Vec::new(),
            };
            for c in &arbiter_cols {
                arbiter_refs.push(Expr::Column {
                    table: None,
                    name: c.clone(),
                });
            }
        }
        let arbiter_exprs: Vec<&Expr> = arbiter_refs.iter().collect();
        exprs.extend(arbiter_exprs.iter().copied());
        if !exprs.is_empty() {
            check_dml_read_cols(eng, ctx, table, None, &exprs, &[])?;
        }
    }
    // v0.12/v0.84: duplicate target columns are 42701 in PostgreSQL —
    // but only for whole-column duplicates. PG19
    // (transformInsertTargetList) allows repeated *partial* (indirection)
    // targets on the same column (`INSERT INTO t (f[1], f[2])`), and
    // rejects a whole-column target mixed with any other assignment to
    // the same column: `column "x" specified more than once`.
    if let Some(targets) = columns {
        let mut whole = std::collections::HashSet::new();
        let mut partial = std::collections::HashSet::new();
        for t in targets {
            if t.indirection.is_empty() {
                if !whole.insert(&t.name) || partial.contains(&t.name) {
                    return Err(exec_err(
                        "42701",
                        format!("column \"{}\" specified more than once", t.name),
                    ));
                }
            } else if whole.contains(&t.name) {
                return Err(exec_err(
                    "42701",
                    format!("column \"{}\" specified more than once", t.name),
                ));
            } else {
                partial.insert(&t.name);
            }
        }
    }
    // v0.10: WITH materialization (validated; plain INSERT cannot reference
    // the CTEs, but subqueries in RETURNING/ON CONFLICT can).
    let ctes = materialize_dml_ctes(eng, &mut *ctx, with)?;
    // v0.10: INSERT...SELECT: run the SELECT and convert rows to insert
    // values. The CTEs are already materialized above.
    let select_rows: Option<Vec<Row>> = if let Some(sel) = select {
        let mut lock_ids = Vec::new();
        let mut q = Q {
            eng,
            snap: ctx.snap,
            own: ctx.own,
            all_xids: ctx.all_xids.clone(),
            session: ctx.session,
            role: ctx.role,
            read_only: ctx.read_only,
            depth: 0,
            lock_ids: &mut lock_ids,
            ctes: ctes.clone(),
            wctx: None,
            srf_vals: Vec::new(),
            grouping_union: None,
            grouping_frame: Vec::new(),
            priv_scopes: Vec::new(),
            priv_role_override: None,
            hashed_exists: Rc::new(RefCell::new(HashMap::new())),
            immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
            plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
            hashed_in: Rc::new(RefCell::new(Vec::new())),
            pending_updates: None,
            write: Some(qwrite_from_ctx(
                &mut *ctx.writes,
                ctx.write_xid,
                ctx.level,
                ctx.default_toast_compression,
            )),
        };
        let out = run_select(&mut q, sel, &[])?;
        Some(out.rows)
    } else {
        None
    };
    // v0.10: resolve the ON CONFLICT arbiter before building rows (needs
    // the table metadata).
    let (meta_for_upsert, partitioned_upsert) = {
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?;
        // v0.71: PG19 implements ON CONFLICT against partitioned tables
        // (route each row to its leaf, then arbitrate per leaf — see the
        // upsert loop below). Partitioned *temporary* tables stay
        // rejected: their constraints have no backing indexes to map.
        if on_conflict.is_some()
            && t.partition.is_some()
            && eng.db.is_temp_table(ctx.session, table)
        {
            return Err(exec_err(
                "0A000",
                "ON CONFLICT on a partitioned temporary table is not supported yet",
            ));
        }
        // A partitioned target that is not a leaf (a parent, a
        // sub-partitioned intermediate, or a partitioned table with no
        // children yet): rows route to leaves before conflict
        // arbitration. True leaves keep the single-table path.
        // (v0.72: `is_partitioned` is the honest discriminator — a
        // childless partitioned table is not a leaf.)
        let partitioned = t.partition.as_ref().is_some_and(|p| p.is_partitioned);
        (TableMeta::of(t), partitioned)
    };
    let upsert: Option<UpsertPlan> = match on_conflict {
        None => None,
        Some(oc) => Some(plan_upsert(eng, ctx, table, oc, &meta_for_upsert)?),
    };
    // Validate everything before mutating (statement atomicity).
    let new_rows: Vec<Row> = {
        let meta = {
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .ok_or_else(|| {
                    exec_err("42P01", format!("relation \"{}\" does not exist", table))
                })?;
            TableMeta::of(t)
        };
        let ncols = meta.columns.len();
        // v0.65: PG's first-N rule (INSERT reference): with no column
        // list, a row shorter than the table targets the first N
        // columns; the rest take defaults. More expressions than
        // columns is still 42601.
        // v0.84: targets keep their indirection slice for the row
        // builder (`&[]` = whole column on the no-list path).
        let targets: Vec<(usize, &[InsertIndirection])> = match columns {
            Some(tgts) => tgts
                .iter()
                .map(|t| {
                    meta.columns
                        .iter()
                        .position(|(c, _)| c == &t.name)
                        .map(|idx| (idx, t.indirection.as_slice()))
                        .ok_or_else(|| {
                            exec_err(
                                "42703",
                                format!(
                                    "column \"{}\" of relation \"{}\" does not exist",
                                    t.name, table
                                ),
                            )
                        })
                })
                .collect::<Result<_, _>>()?,
            // v0.65: PG's first-N rule (INSERT reference): with no column
            // list, a row shorter than the table targets the first N
            // columns; the rest take defaults. More expressions than
            // columns is still 42601.
            None => {
                let width = if let Some(srows) = &select_rows {
                    srows.first().map(|r| r.len()).unwrap_or(0)
                } else {
                    rows.first().map(|r| r.len()).unwrap_or(0)
                };
                if width > ncols {
                    return Err(exec_err(
                        "42601",
                        "INSERT has more expressions than target columns".to_string(),
                    ));
                }
                (0..width)
                    .map(|i| (i, &[][..] as &[InsertIndirection]))
                    .collect()
            }
        };
        let mut built: Vec<Row> = Vec::new();
        // v0.10: INSERT...SELECT: validate column count and use the
        // SELECT's rows directly (already Values).
        if let Some(srows) = select_rows {
            // v0.84: indirection index expressions are row-independent —
            // resolve them once. Only pays for a Q when some target
            // actually carries indirection.
            let resolved: Vec<Vec<ResolvedIndirection>> =
                if targets.iter().any(|(_, indir)| !indir.is_empty()) {
                    let mut lock_ids = Vec::new();
                    let mut q = Q {
                        eng,
                        snap: ctx.snap,
                        own: ctx.own,
                        all_xids: ctx.all_xids.clone(),
                        session: ctx.session,
                        role: ctx.role,
                        read_only: ctx.read_only,
                        depth: 0,
                        lock_ids: &mut lock_ids,
                        ctes: ctes.clone(),
                        wctx: None,
                        srf_vals: Vec::new(),
                        grouping_union: None,
                        grouping_frame: Vec::new(),
                        priv_scopes: Vec::new(),
                        priv_role_override: None,
                        hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                        immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                        hashed_in: Rc::new(RefCell::new(Vec::new())),
                        pending_updates: None,
                        write: Some(qwrite_from_ctx(
                            &mut *ctx.writes,
                            ctx.write_xid,
                            ctx.level,
                            ctx.default_toast_compression,
                        )),
                    };
                    targets
                        .iter()
                        .map(|(_, indir)| resolve_insert_indirection(&mut q, indir))
                        .collect::<Result<Vec<_>, _>>()?
                } else {
                    targets.iter().map(|_| Vec::new()).collect()
                };
            // v2.47 Bolt: `meta` is invariant across every row of this
            // INSERT, so the generated-column eval schema is built once
            // here instead of once per row inside the loop.
            let gen_schema = generated_columns_schema(&meta);
            for cells in srows {
                if cells.len() != targets.len() {
                    // v0.65: same width rule as VALUES above.
                    let msg = if columns.is_some() {
                        format!(
                            "INSERT has {} expressions but {} target columns",
                            cells.len(),
                            targets.len(),
                        )
                    } else {
                        "VALUES lists must all be the same length".to_string()
                    };
                    return Err(exec_err("42601", msg));
                }
                let mut values = vec![Value::Null; ncols];
                let mut explicit = vec![false; ncols];
                for (j, v) in cells.iter().enumerate() {
                    let (ti, indir) = targets[j];
                    let (cname, ctype) = &meta.columns[ti];
                    // v2.28: identity rules for INSERT...SELECT rows
                    // (same as VALUES: ALWAYS needs OVERRIDING SYSTEM,
                    // OVERRIDING USER discards the source value).
                    {
                        let idk = meta.identity.get(ti).copied().unwrap_or(0);
                        if idk != 0 && indir.is_empty() {
                            if overriding == Some(b'u') {
                                continue;
                            }
                            if idk == b'a' && overriding != Some(b's') {
                                return Err(exec_err(
                                    "428C9",
                                    format!(
                                        "cannot insert a non-DEFAULT value into column \"{}\"",
                                        cname
                                    ),
                                ));
                            }
                        }
                    }
                    if !indir.is_empty() {
                        // v0.84: indirection target in INSERT...SELECT.
                        // SELECT rows are Values, so coerce to the leaf
                        // type (assignment coercion), then build from a
                        // NULL base like the VALUES path.
                        let comp = meta.composite_types.get(ti).and_then(|o| o.as_deref());
                        let (leaf_ct, _) = insert_leaf_type(eng, ctype, comp, indir, cname, table)?;
                        let coerced = match &leaf_ct {
                            ColType::Numeric(tm) => match v {
                                Value::Numeric(n) => {
                                    apply_numeric_typmod(n.clone(), *tm).map(Value::Numeric)?
                                }
                                _ => coerce_value(v.clone(), &leaf_ct, cname)?,
                            },
                            _ => coerce_value(v.clone(), &leaf_ct, cname)?,
                        };
                        let cur = std::mem::replace(&mut values[ti], Value::Null);
                        values[ti] = assign_insert_indirection(
                            eng,
                            cur,
                            &resolved[j],
                            coerced,
                            ctype,
                            comp,
                            cname,
                        )?;
                    } else {
                        // v0.60: INSERT...SELECT applies the numeric(p,s)
                        // typmod like any other assignment (PG's
                        // apply_typmod); the SELECT's rows are Values, not
                        // pre-coerced to the target type.
                        // v2.25: PG applies the full assignment cast to
                        // INSERT...SELECT source rows (coerce_to_target
                        // type in nodeModifyTable / transformInsertRow);
                        // the old typmod-only special case stored raw
                        // values of the wrong type (a Numeric 65536.000
                        // sitting in an integer column). coerce_value
                        // covers the typmod case internally.
                        values[ti] = coerce_value(v.clone(), ctype, cname)?;
                    }
                    explicit[ti] = true;
                }
                // Fill defaults, check constraints (same as VALUES path).
                for (i, d) in meta.defaults.iter().enumerate() {
                    if !explicit[i] {
                        if let Some(d) = d {
                            let (cname, ctype) = &meta.columns[i];
                            values[i] = eval_default(
                                eng,
                                ctx.snap,
                                ctx.own,
                                ctx.session,
                                ctx.role,
                                d,
                                ctype,
                                cname,
                            )?;
                        }
                    }
                }
                // v1.88: stamp user range type names (INSERT...SELECT
                // path; the VALUES path stamps via
                // coerce_assign_composite).
                let mut values = values;
                for ci in 0..values.len() {
                    if let Some(tname) = meta.composite_types.get(ci).and_then(|o| o.as_deref()) {
                        let v = std::mem::replace(&mut values[ci], Value::Null);
                        values[ci] = coerce_assign_composite(eng, v, Some(tname))?;
                    }
                }
                // v2.03: generated columns materialize on write.
                compute_generated_columns_with_schema(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    &meta,
                    &gen_schema,
                    &mut values,
                )?;
                // v2.53: timestamp typmod rounding at assignment.
                apply_ts_typmods(&meta, &mut values);
                check_row_constraints(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    &meta,
                    table,
                    &values,
                )?;
                built.push(Row::new(values));
            }
        } else {
            // v0.24: expression VALUES (`INSERT ... VALUES (repeat(...))`)
            // need an evaluation context; build it once for all rows.
            let mut lock_ids = Vec::new();
            let mut q = Q {
                eng,
                snap: ctx.snap,
                own: ctx.own,
                all_xids: ctx.all_xids.clone(),
                session: ctx.session,
                role: ctx.role,
                read_only: ctx.read_only,
                depth: 0,
                lock_ids: &mut lock_ids,
                ctes: ctes.clone(),
                wctx: None,
                srf_vals: Vec::new(),
                grouping_union: None,
                grouping_frame: Vec::new(),
                priv_scopes: Vec::new(),
                priv_role_override: None,
                hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                hashed_in: Rc::new(RefCell::new(Vec::new())),
                pending_updates: None,
                write: Some(qwrite_from_ctx(
                    &mut *ctx.writes,
                    ctx.write_xid,
                    ctx.level,
                    ctx.default_toast_compression,
                )),
            };
            built = Vec::with_capacity(rows.len());
            // v0.72: expand top-level set-returning calls in VALUES
            // (PG19 ROWS FROM: `VALUES (generate_series(1,3))` is three
            // rows). Width is unchanged by expansion, so the
            // targets/width checks above still apply.
            let rows = expand_insert_srf_rows(&mut q, rows)?;
            // v2.47 Bolt: `meta` is invariant across every row of this
            // INSERT, so the generated-column eval schema is built once
            // here instead of once per row inside the loop.
            let gen_schema = generated_columns_schema(&meta);
            for row in &rows {
                if row.len() != targets.len() {
                    // v0.65: explicit lists need the exact count; with no
                    // list the first row set the width, so a mismatch means
                    // ragged VALUES lists (PG: 42601 "VALUES lists must all
                    // be the same length").
                    let msg = if columns.is_some() {
                        format!(
                            "INSERT has {} expressions but {} target columns",
                            row.len(),
                            targets.len()
                        )
                    } else {
                        "VALUES lists must all be the same length".to_string()
                    };
                    return Err(exec_err("42601", msg));
                }
                let mut values = vec![Value::Null; ncols];
                let mut explicit = vec![false; ncols];
                for (v, &(ci, indir)) in row.iter().zip(targets.iter()) {
                    let (cname, ctype) = &meta.columns[ci];
                    // v2.03: a non-DEFAULT value into a generated
                    // column is 428C9 (PG19 "cannot insert a
                    // non-DEFAULT value into column"); DEFAULT is the
                    // one accepted spelling.
                    if meta.gen_cols.get(ci).is_some_and(|g| g.is_some())
                        && !matches!(v, InsertValue::Default)
                    {
                        return Err(exec_err(
                            "428C9",
                            format!(
                                "cannot insert a non-DEFAULT value into column \"{}\"",
                                cname
                            ),
                        ));
                    }
                    // v2.28: identity columns (PG19 rewriteInsertRows /
                    // nodeModifyTable): an explicit non-DEFAULT value
                    // into a GENERATED ALWAYS column is 428C9 unless
                    // OVERRIDING SYSTEM VALUE; OVERRIDING USER VALUE
                    // discards the user value for identity columns of
                    // either kind (the column stays un-explicit, so
                    // the default fill below supplies nextval).
                    {
                        let idk = meta.identity.get(ci).copied().unwrap_or(0);
                        if idk != 0 && !matches!(v, InsertValue::Default) {
                            if overriding == Some(b'u') && indir.is_empty() {
                                continue;
                            }
                            if idk == b'a' && overriding != Some(b's') {
                                return Err(exec_err(
                                    "428C9",
                                    format!(
                                        "cannot insert a non-DEFAULT value into column \"{}\"",
                                        cname
                                    ),
                                ));
                            }
                        }
                    }
                    // v0.84: indirection targets (`f2[1]`, `f3.if2`).
                    // PG19 rejects DEFAULT into an indirection path
                    // with 0A000 before evaluating any default, coerces
                    // the value to the type at the END of the path, and
                    // builds the column value from a NULL base.
                    if !indir.is_empty() {
                        if matches!(v, InsertValue::Default) {
                            let msg = match &indir[0] {
                                InsertIndirection::Index(_) => {
                                    "cannot set an array element to DEFAULT"
                                }
                                _ => "cannot set a subfield to DEFAULT",
                            };
                            return Err(exec_err("0A000", msg));
                        }
                        let comp = meta.composite_types.get(ci).and_then(|o| o.as_deref());
                        let (leaf_ct, _leaf_comp) =
                            insert_leaf_type(q.eng, ctype, comp, indir, cname, table)?;
                        let steps = resolve_insert_indirection(&mut q, indir)?;
                        let raw = match v {
                            InsertValue::Lit(l) => coerce_literal(l, &leaf_ct, cname)?,
                            InsertValue::Param(n) => {
                                return Err(exec_err(
                                    "42P02",
                                    format!("there is no parameter ${}", n),
                                ));
                            }
                            InsertValue::Expr(e) => {
                                let val = eval_expr(&mut q, &[], e)?;
                                coerce_value(val, &leaf_ct, cname)?
                            }
                            InsertValue::Default => {
                                unreachable!("v0.84: DEFAULT with indirection rejected above")
                            }
                        };
                        let cur = std::mem::replace(&mut values[ci], Value::Null);
                        values[ci] =
                            assign_insert_indirection(q.eng, cur, &steps, raw, ctype, comp, cname)?;
                    } else {
                        values[ci] = match v {
                            InsertValue::Lit(l) => coerce_literal(l, ctype, cname)?,
                            InsertValue::Param(n) => {
                                return Err(exec_err(
                                    "42P02",
                                    format!("there is no parameter ${}", n),
                                ));
                            }
                            // v0.24: general expressions in VALUES — evaluate,
                            // then coerce to the column type like PG's
                            // assignment cast.
                            InsertValue::Expr(e) => {
                                let val = eval_expr(&mut q, &[], e)?;
                                coerce_value(val, ctype, cname)?
                            }
                            // v0.9: DEFAULT in VALUES applies the column default.
                            // v0.85: falls back to the domain's DEFAULT (PG19).
                            InsertValue::Default => {
                                let dd = domain_default(q.eng, &meta, ci).cloned();
                                match meta.defaults[ci].as_ref().or(dd.as_ref()) {
                                    Some(d) => eval_default(
                                        q.eng,
                                        ctx.snap,
                                        ctx.own,
                                        ctx.session,
                                        ctx.role,
                                        d,
                                        ctype,
                                        cname,
                                    )?,
                                    None => Value::Null,
                                }
                            }
                        };
                        // v0.85: bare ROW() into a composite (or
                        // domain-over-composite) column — coerce by
                        // position (PG19 assignment coercion).
                        let comp = meta.composite_types.get(ci).and_then(|o| o.as_deref());
                        let assigned = std::mem::replace(&mut values[ci], Value::Null);
                        values[ci] = coerce_assign_composite(q.eng, assigned, comp)?;
                    }
                    explicit[ci] = true;
                }
                // v0.9: fill defaults for columns not mentioned.
                for (i, d) in meta.defaults.iter().enumerate() {
                    if !explicit[i] {
                        // v0.85: fall back to the domain's DEFAULT (PG19).
                        let dd = domain_default(q.eng, &meta, i).cloned();
                        if let Some(d) = d.as_ref().or(dd.as_ref()) {
                            let (cname, ctype) = &meta.columns[i];
                            values[i] = eval_default(
                                q.eng,
                                ctx.snap,
                                ctx.own,
                                ctx.session,
                                ctx.role,
                                d,
                                ctype,
                                cname,
                            )?;
                        }
                    }
                }
                // v2.03: generated columns materialize on write.
                compute_generated_columns_with_schema(
                    q.eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    &meta,
                    &gen_schema,
                    &mut values,
                )?;
                // v2.53: timestamp typmod rounding at assignment.
                apply_ts_typmods(&meta, &mut values);
                // v0.9: NOT NULL + CHECK.
                check_row_constraints(
                    q.eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    &meta,
                    table,
                    &values,
                )?;
                built.push(Row::new(values));
            }
        } // end else (VALUES path)
        // v0.8: statement-atomic UNIQUE enforcement — every row is checked
        // against the indexes and against earlier rows of this statement
        // before any version is pushed. v0.10: skipped when there is an
        // ON CONFLICT clause — conflicts are resolved per row instead.
        // v0.71: a partitioned target enforces each leaf's unique indexes
        // (the parent's own indexes hold no rows).
        if upsert.is_none() {
            let is_partitioned_parent = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.parent.is_none()));
            if is_partitioned_parent {
                check_partitioned_insert_unique(eng, ctx, table, &built)?;
            } else {
                check_insert_unique(eng, table, &built, ctx.snap, &ctx.all_xids, ctx.session)?;
            }
            // v2.44: EXCLUDE constraint enforcement for plain
            // (non-partitioned) targets; the partitioned path checks
            // per leaf inside check_partitioned_insert_unique.
            if !is_partitioned_parent {
                let batch: Vec<Vec<Value>> = built.iter().map(|r| r[..].to_vec()).collect();
                crate::exec::indexes::check_exclusion_batch(eng, ctx, table, &batch, &[])?;
            }
        }
        // v0.9: child-side foreign keys. v2.15: PG queues RI checks
        // to end of statement, so ALL rows of this statement are
        // visible to every row's check — including the row itself
        // and rows after it (self-referencing multi-row INSERTs
        // like (0,0),(1,1) satisfy their own FKs).
        // v2.72: for a PLAIN insert the check moves to after the
        // statement's AFTER INSERT triggers have fired (PG19's RI
        // check is itself an AFTER ROW trigger: rows provisioned by
        // earlier-firing AFTER triggers — or by cast functions the
        // check itself invokes — must be visible to it). The check
        // runs below, per routed leaf over the stored images. The
        // upsert path keeps the inline check here; its DO UPDATE
        // arm re-checks the updated image separately.
        if upsert.is_some() {
            for values in built.iter() {
                check_fk_child_row(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    &meta,
                    table,
                    values,
                    &built,
                    None,
                )?;
            }
        }
        built
    };
    // v1.00: fire BEFORE INSERT FOR EACH ROW triggers on the target
    // table before ON CONFLICT planning and partition routing. PG19
    // fires the target's triggers first; the partition router fires
    // each leaf's triggers after routing (see route_partition_inserts).
    // Suppressed rows (RETURN NULL) never reach the arbiter or the
    // router.
    let new_rows: Vec<Row> = {
        let target_cols: Vec<(String, ColType)> = {
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("target still visible");
            t.columns.clone()
        };
        let fired: Vec<Row> =
            fire_before_insert_triggers(eng, ctx, table, &target_cols, &new_rows)?
                .into_iter()
                .flatten()
                .collect();
        // v1.00: PG validates CHECK/NOT NULL after BEFORE triggers fire,
        // so re-validate the post-trigger rows (a trigger may have
        // broken a constraint, e.g. the mlparted11_trig fixture).
        if fired.len() != new_rows.len()
            || fired
                .iter()
                .zip(new_rows.iter())
                .any(|(a, b)| a[..] != b[..])
        {
            let meta = {
                let t = eng
                    .db
                    .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("target still visible");
                TableMeta::of(t)
            };
            for row in &fired {
                check_row_constraints(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    &meta,
                    table,
                    &row[..],
                )?;
            }
        }
        fired
    };
    // v1.95: row-level security WITH CHECK on every new row (PG19
    // ExecWithCheckOptions, WCO_RLS_INSERT_CHECK; the SELECT policies
    // join as checks when RETURNING requires SELECT perms). Runs on
    // the post-trigger rows, before conflict arbitration — PG checks
    // the proposed row as part of speculative insertion too.
    {
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("target still visible");
        if t.rls_enabled {
            let t = t.clone();
            let schema: Vec<QCol> = t
                .columns
                .iter()
                .map(|(n, ty)| QCol {
                    qual: table.to_string(),
                    name: n.clone(),
                    ty: *ty,
                    hidden: false,
                    src_ord: 0,
                })
                .collect();
            for row in &new_rows {
                rls_check_new_row_ctx(
                    eng,
                    ctx,
                    &t,
                    table,
                    PolicyCmd::Insert,
                    !returning.is_empty(),
                    false,
                    &schema,
                    &row[..],
                )?;
            }
        }
    }
    // v0.10: plan the per-row ON CONFLICT resolution. No mutation happens
    // here, so a failed row still leaves the statement atomic. Tracks:
    // - inserts: (new row id, values) to insert,
    // - updates: (target table, conflict row id, prev xmax, new values)
    //   for DO UPDATE,
    // - ret_rows: RETURNING source rows in statement order (inserted values
    //   or updated new values; skipped rows contribute nothing).
    // Same-statement conflicts are detected via `key_map`: (index name,
    // key bytes) -> row id of a planned insert.
    let mut inserts: Vec<(u64, Row)> = Vec::new();
    let mut updates: Vec<(String, u64, u64, Row)> = Vec::new();
    let mut ret_rows: Vec<Row> = Vec::new();
    // v1.96: rows produced by ON CONFLICT DO SELECT (subset of
    // ret_rows) — the statement result when no RETURNING is given.
    let mut doselect_out: Vec<(Row, RowProv)> = Vec::new();
    // v1.40: per-row provenance for RETURNING system columns, parallel
    // to ret_rows. `table` is the leaf holding the post-DML version
    // (partition routing); `qual` is the target's range qualifier.
    let mut ret_prov: Vec<RowProv> = Vec::new();
    // v1.40: upsert DO UPDATE rows whose new version id is allocated
    // after planning: (ret_prov index, updates index).
    let mut ret_prov_fixups: Vec<(usize, usize)> = Vec::new();
    if let Some(plan) = &upsert {
        let mut key_map: HashMap<(String, Vec<u8>), u64> = HashMap::new();
        // Latest planned values per row id (planned inserts and the new
        // values of planned updates), for chained same-statement conflicts.
        // Stored in the row's home table column order (the leaf's, for a
        // partitioned target).
        let mut latest: HashMap<u64, Row> = HashMap::new();
        // v0.71: per-leaf upsert contexts for a partitioned target, and
        // the home leaf of each planned insert (for the DO UPDATE
        // cross-partition check on same-statement conflicts).
        let mut leaf_ctxs: HashMap<String, LeafUpsertCtx> = HashMap::new();
        // v0.71: PG19 deterministic DO UPDATE — one row cannot be
        // affected twice by the same statement (21000). Tracks
        // (conflict-search table, row id) of completed DO UPDATEs.
        let mut do_updated: std::collections::HashSet<(String, u64)> =
            std::collections::HashSet::new();
        // v1.96 finishing pass: same second-time tracking for
        // DO SELECT (PG19 nodeModifyTable 21000).
        let mut do_selected: std::collections::HashSet<(String, u64)> =
            std::collections::HashSet::new();
        let mut planned_leaf: HashMap<u64, String> = HashMap::new();
        // Schemas for DO UPDATE evaluation: excluded first, target last
        // (unqualified columns resolve to the target, like Postgres).
        let tgt_qual: String = alias.clone().unwrap_or_else(|| table.to_string());
        let mk_schemas = || {
            let tgt: Vec<QCol> = meta_for_upsert
                .columns
                .iter()
                .map(|(n, ty)| QCol {
                    qual: tgt_qual.clone(),
                    name: n.clone(),
                    ty: *ty,

                    hidden: false,
                    src_ord: 0,
                })
                .collect();
            let excl: Vec<QCol> = meta_for_upsert
                .columns
                .iter()
                .map(|(n, ty)| QCol {
                    qual: "excluded".to_string(),
                    name: n.clone(),
                    ty: *ty,

                    hidden: false,
                    src_ord: 0,
                })
                .collect();
            (excl, tgt)
        };
        for values in &new_rows {
            // v0.71: partitioned target — route the row to its leaf first
            // (PG19: tuple routing precedes ON CONFLICT arbitration), then
            // arbitrate in the leaf's column order and index space.
            // `ctable`/`cvalues`/`arbiters` are the conflict-search target:
            // the leaf for a partitioned target, else the table itself.
            // v2.08: arbiters carry their nulls_not_distinct flag;
            // NULL key parts skip same-statement tracking only for
            // NULLS DISTINCT indexes.
            let (ctable, cvalues, arbiters): (String, Vec<Value>, Vec<(String, Vec<usize>, bool)>) =
                if partitioned_upsert {
                    let leaf = find_row_leaf(eng, ctx, table, values)?;
                    if !leaf_ctxs.contains_key(&leaf) {
                        let lu = leaf_upsert_ctx(eng, ctx, plan, &leaf)?;
                        leaf_ctxs.insert(leaf.clone(), lu);
                    }
                    let lu = &leaf_ctxs[&leaf];
                    let cvalues =
                        remap_parent_to_leaf(&meta_for_upsert.columns, &lu.cols, &values[..]);
                    let arbiters = if plan.explicit_arbiter {
                        lu.arbiters.clone()
                    } else {
                        lu.all_unique.clone()
                    };
                    (leaf, cvalues, arbiters)
                } else {
                    (
                        table.to_string(),
                        values.to_vec(),
                        plan.indexes
                            .iter()
                            .zip(plan.arbiter_nnd.iter())
                            .map(|((n, c), nnd)| (n.clone(), c.clone(), *nnd))
                            .collect(),
                    )
                };
            // 1. Conflict with a table row?
            let mut conflict: Option<u64> = None;
            for (iname, _, _) in &arbiters {
                if let Some(id) = eng.db.unique_conflict_row(
                    &ctable,
                    iname,
                    &cvalues,
                    None,
                    ctx.snap,
                    &ctx.all_xids,
                    ctx.session,
                ) {
                    conflict = Some(id);
                    break;
                }
            }
            // 2. Conflict with a row planned earlier in this statement?
            if conflict.is_none() {
                for (iname, kcols, nnd) in &arbiters {
                    // NULL key parts never conflict (NULLS DISTINCT).
                    if !nnd && kcols.iter().any(|&c| cvalues[c] == Value::Null) {
                        continue;
                    }
                    if let Some(id) = key_map.get(&(iname.clone(), arbiter_key(&cvalues, kcols))) {
                        conflict = Some(*id);
                        break;
                    }
                }
            }
            // 2b. v2.08: with an explicit arbiter, a violation on a
            // NON-arbiter unique index is not absorbed by the action —
            // PG's speculative insertion checks every unique index and
            // only the arbiter's conflict is actionable (insert_conflict
            // #71: ON CONFLICT ON CONSTRAINT <distinct constraint> with
            // a NULL key passes that constraint, then the NULLS NOT
            // DISTINCT index raises its own 23505). Without an explicit
            // arbiter the arbiter list already covers every index.
            if conflict.is_none() && plan.explicit_arbiter {
                let non_arbiters: Vec<(String, Vec<usize>, bool)> = if partitioned_upsert {
                    let lu = &leaf_ctxs[&ctable];
                    lu.all_unique
                        .iter()
                        .filter(|(n, _, _)| !lu.arbiters.iter().any(|(a, _, _)| a == n))
                        .cloned()
                        .collect()
                } else if eng.db.is_temp_table(ctx.session, table) {
                    // Temp tables arbitrate on constraint definitions
                    // (no backing indexes); the non-arbiter set is the
                    // remaining UNIQUE/PK constraints.
                    let t = eng
                        .db
                        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                        .expect("target still visible");
                    let mut out = Vec::new();
                    let mut push = |u: &UniqueDef| {
                        if plan.indexes.iter().any(|(n, _)| n == &u.name) {
                            return;
                        }
                        let cols: Vec<usize> =
                            u.cols.iter().filter_map(|c| t.column_index(c)).collect();
                        if cols.len() == u.cols.len() {
                            out.push((u.name.clone(), cols, u.nulls_not_distinct));
                        }
                    };
                    if let Some(pk) = &t.pkey {
                        push(pk);
                    }
                    for u in &t.uniques {
                        push(u);
                    }
                    out
                } else {
                    eng.db
                        .visible_indexes_for(table, ctx.snap, &ctx.all_xids, ctx.session)
                        .into_iter()
                        .filter(|ix| {
                            ix.def.unique
                                && ix.def.planner_usable
                                && !plan.indexes.iter().any(|(n, _)| n == &ix.def.name)
                        })
                        .map(|ix| {
                            (
                                ix.def.name.clone(),
                                ix.def.cols.clone(),
                                ix.def.nulls_not_distinct,
                            )
                        })
                        .collect()
                };
                let mut violated: Vec<String> = Vec::new();
                for (iname, icols, innd) in &non_arbiters {
                    if !innd && icols.iter().any(|&c| cvalues[c] == Value::Null) {
                        continue;
                    }
                    let hit_table = eng.db.unique_conflict_row(
                        &ctable,
                        iname,
                        &cvalues,
                        None,
                        ctx.snap,
                        &ctx.all_xids,
                        ctx.session,
                    );
                    let hit_planned = latest.iter().any(|(pid, prow)| {
                        (!partitioned_upsert
                            || planned_leaf.get(pid).map(|l| l.as_str()) == Some(ctable.as_str()))
                            && temp_key_eq(icols, prow, &cvalues)
                    });
                    if hit_table.is_some() || hit_planned {
                        violated.push(iname.clone());
                    }
                }
                if !violated.is_empty() {
                    // Deferred non-arbiter constraints queue like any
                    // other DML violation; immediate ones raise 23505
                    // naming the constraint/index.
                    resolve_unique_violations(eng, ctx, &ctable, violated)?;
                }
            }
            // v2.31: WITHOUT OVERLAPS probe — the backing GiST index
            // is catalog-only, so arbiter machinery above cannot see
            // exclusion conflicts. Bare DO NOTHING and a WO
            // constraint arbiter absorb them (skip); every other
            // action/arbiter combination surfaces 23P01.
            if conflict.is_none() {
                if let Some(t) = eng
                    .db
                    .find_table(&ctable, ctx.snap, &ctx.all_xids, ctx.session)
                {
                    let defs = crate::exec::indexes::wo_defs(t);
                    if !defs.is_empty() {
                        // v2.31 fix: clone the (Arc-backed) Row itself
                        // instead of deep-copying its cells -- see
                        // check_without_overlaps_batch in indexes.rs.
                        let mut existing: Vec<Row> = t
                            .rows
                            .iter()
                            .filter(|r| crate::storage::row_visible(r, ctx.snap, &ctx.all_xids))
                            .map(|r| r.values.clone())
                            .collect();
                        for (pid, prow) in &latest {
                            if !partitioned_upsert
                                || planned_leaf.get(pid).map(|l| l.as_str())
                                    == Some(ctable.as_str())
                            {
                                existing.push(prow.clone());
                            }
                        }
                        for def in defs {
                            match crate::exec::indexes::check_one_wo_def(
                                t,
                                &ctable,
                                def,
                                &[cvalues.clone()],
                                &existing,
                                false,
                            ) {
                                Ok(()) => {}
                                Err(e) if e.code == "23P01" => {
                                    let absorb = matches!(&plan.action, ConflictAction::DoNothing)
                                        && (!plan.explicit_arbiter || plan.wo_arbiter);
                                    if absorb {
                                        conflict = Some(0);
                                    } else {
                                        return Err(e);
                                    }
                                }
                                Err(e) => return Err(e),
                            }
                            if conflict.is_some() {
                                break;
                            }
                        }
                    }
                }
            }
            // v2.44: EXCLUDE probe — same shape as the WO probe
            // above (the backing index is catalog-only). Bare DO
            // NOTHING and an arbiter naming THIS exclusion
            // constraint absorb the conflict; a deferred constraint
            // queues instead of erroring; anything else is 23P01.
            if conflict.is_none() {
                if let Some(t) = eng
                    .db
                    .find_table(&ctable, ctx.snap, &ctx.all_xids, ctx.session)
                    .cloned()
                {
                    let defs: Vec<ExclDef> = if !t.excls.is_empty() {
                        t.excls.clone()
                    } else if ctable != table {
                        eng.db
                            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                            .map(|rt| rt.excls.clone())
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if !defs.is_empty() {
                        let mut existing: Vec<Row> = t
                            .rows
                            .iter()
                            .filter(|r| crate::storage::row_visible(r, ctx.snap, &ctx.all_xids))
                            .map(|r| r.values.clone())
                            .collect();
                        for (pid, prow) in &latest {
                            if !partitioned_upsert
                                || planned_leaf.get(pid).map(|l| l.as_str())
                                    == Some(ctable.as_str())
                            {
                                existing.push(prow.clone());
                            }
                        }
                        for def in &defs {
                            if crate::exec::indexes::excl_deferred_now(eng, ctx, &ctable, def) {
                                crate::exec::deferred::queue_excl(
                                    eng,
                                    ctx.session,
                                    &ctable,
                                    &def.name,
                                );
                                continue;
                            }
                            match crate::exec::indexes::check_one_excl_def(
                                eng,
                                ctx,
                                &t,
                                &ctable,
                                def,
                                &[cvalues.clone()],
                                &existing,
                                false,
                            ) {
                                Ok(()) => {}
                                Err(e) if e.code == "23P01" => {
                                    let absorb = matches!(&plan.action, ConflictAction::DoNothing)
                                        && (!plan.explicit_arbiter
                                            || plan.excl_arbiter.as_deref()
                                                == Some(def.name.as_str()));
                                    if absorb {
                                        conflict = Some(0);
                                    } else {
                                        return Err(e);
                                    }
                                }
                                Err(e) => return Err(e),
                            }
                            if conflict.is_some() {
                                break;
                            }
                        }
                    }
                }
            }
            let Some(tid) = conflict else {
                // No conflict: insert.
                let id = eng.alloc_row_id();
                for (iname, kcols, nnd) in &arbiters {
                    if !nnd && kcols.iter().any(|&c| cvalues[c] == Value::Null) {
                        continue;
                    }
                    key_map.insert((iname.clone(), arbiter_key(&cvalues, kcols)), id);
                }
                if partitioned_upsert {
                    planned_leaf.insert(id, ctable.clone());
                }
                latest.insert(id, Row::new(cvalues));
                // Inserts stay in target (parent) column order: the
                // partition router remaps them per leaf.
                inserts.push((id, values.clone()));
                ret_rows.push(values.clone());
                // v1.40: ctable is the leaf for a partitioned target,
                // else the table itself.
                ret_prov.push(RowProv {
                    qual: table.to_string(),
                    table: ctable.clone(),
                    row_id: id,
                });
                continue;
            };
            match &plan.action {
                ConflictAction::DoNothing => {
                    // Skipped: contributes no row and no RETURNING output.
                }
                ConflictAction::DoSelect {
                    where_, for_update, ..
                } => {
                    // v1.96: PG19 ON CONFLICT DO SELECT — the
                    // conflicting (existing) row is returned as if
                    // selected: it feeds RETURNING, and without
                    // RETURNING it forms the statement's result set.
                    // The optional WHERE filters the existing row.
                    // v1.96 finishing pass: plain DO SELECT may
                    // return the same row repeatedly, but FOR UPDATE
                    // locks it: PG19 nodeModifyTable raises 21000
                    // when the lock target was inserted by this same
                    // statement (it is already "affected") or was
                    // already selected FOR UPDATE by it.
                    if *for_update
                        && (latest.contains_key(&tid) || !do_selected.insert((ctable.clone(), tid)))
                    {
                        return Err(exec_err(
                            "21000",
                            "ON CONFLICT DO SELECT command cannot affect row a second time",
                        ));
                    }
                    let target_values: Row = match latest.get(&tid) {
                        Some(v) => v.clone(),
                        None => row_values_by_id(eng, ctx, &ctable, tid)
                            .ok_or_else(|| exec_err("XX000", "upsert conflict target vanished"))?,
                    };
                    let target_parent: Vec<Value> = if partitioned_upsert {
                        let lu = &leaf_ctxs[&ctable];
                        remap_row_to_parent(&lu.cols, &meta_for_upsert.columns, &target_values[..])
                    } else {
                        target_values.to_vec()
                    };
                    // v1.96 finishing pass: RLS for the DO SELECT path
                    // (PG19 rowsecurity.c ON CONFLICT block): the
                    // existing row must pass the SELECT policies'
                    // USING group as a check (WCO_RLS_CONFLICT_CHECK);
                    // FOR UPDATE additionally applies the UPDATE
                    // policies' USING group. Mirrors the DO UPDATE
                    // block below.
                    {
                        let tdef = eng
                            .db
                            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                            .expect("target still visible")
                            .clone();
                        if tdef.rls_enabled {
                            let schema: Vec<QCol> = meta_for_upsert
                                .columns
                                .iter()
                                .map(|(n, ty)| QCol {
                                    qual: table.to_string(),
                                    name: n.clone(),
                                    ty: *ty,
                                    hidden: false,
                                    src_ord: 0,
                                })
                                .collect();
                            rls_check_using_as_check_ctx(
                                eng,
                                ctx,
                                &tdef,
                                table,
                                PolicyCmd::Select,
                                &schema,
                                &target_parent[..],
                            )?;
                            if *for_update {
                                rls_check_using_as_check_ctx(
                                    eng,
                                    ctx,
                                    &tdef,
                                    table,
                                    PolicyCmd::Update,
                                    &schema,
                                    &target_parent[..],
                                )?;
                            }
                        }
                    }
                    if let Some(w) = where_ {
                        let (excl_schema, tgt_schema) = mk_schemas();
                        let frames: Vec<(&[QCol], &[Value])> = vec![
                            (&excl_schema, &values[..]),
                            (&tgt_schema, &target_parent[..]),
                        ];
                        let v = eval_dml_expr(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            &frames,
                            None,
                            w,
                            &ctes,
                            None,
                            Some(qwrite_from_ctx(
                                &mut *ctx.writes,
                                ctx.write_xid,
                                ctx.level,
                                ctx.default_toast_compression,
                            )),
                        )?;
                        if v != Value::Bool(true) {
                            continue;
                        }
                    }
                    let rp = RowProv {
                        qual: table.to_string(),
                        table: ctable.clone(),
                        row_id: tid,
                    };
                    ret_rows.push(Row::new(target_parent.clone()));
                    ret_prov.push(rp.clone());
                    doselect_out.push((Row::new(target_parent), rp));
                }
                ConflictAction::DoUpdate { sets, where_ } => {
                    // v0.71: PG19 deterministic DO UPDATE — a row
                    // affected once by this statement cannot be affected
                    // again (21000).
                    if !do_updated.insert((ctable.clone(), tid)) {
                        return Err(exec_err(
                            "21000",
                            "ON CONFLICT DO UPDATE command cannot affect row a second time",
                        ));
                    }
                    // Target values in conflict-target order: latest
                    // planned, else the table row.
                    let target_values: Row = match latest.get(&tid) {
                        Some(v) => v.clone(),
                        None => row_values_by_id(eng, ctx, &ctable, tid)
                            .ok_or_else(|| exec_err("XX000", "upsert conflict target vanished"))?,
                    };
                    // Only real table rows need the concurrency checks;
                    // planned rows are ours.
                    let is_planned = latest.contains_key(&tid);
                    if !is_planned {
                        let t = eng
                            .db
                            .find_table(&ctable, ctx.snap, &ctx.all_xids, ctx.session)
                            .expect("table still visible; engine lock held throughout");
                        let pos = t.row_pos(tid).expect("conflict target still present");
                        let r = &t.rows[pos];
                        check_write_conflict(eng, r.xmax, ctx.level)?;
                        check_row_lock(eng, &ctable, tid, ctx.own)?;
                    }
                    // v0.71: SET/WHERE evaluate against parent-order rows
                    // (the schemas name the target's columns); remap the
                    // leaf-order target up for a partitioned target.
                    let target_parent: Vec<Value> = if partitioned_upsert {
                        let lu = &leaf_ctxs[&ctable];
                        remap_row_to_parent(&lu.cols, &meta_for_upsert.columns, &target_values[..])
                    } else {
                        target_values.to_vec()
                    };
                    let (excl_schema, tgt_schema) = mk_schemas();
                    let frames: Vec<(&[QCol], &[Value])> = vec![
                        (&excl_schema, &values[..]),
                        (&tgt_schema, &target_parent[..]),
                    ];
                    // Optional DO UPDATE ... WHERE: false means skip.
                    if let Some(w) = where_ {
                        let v = eval_dml_expr(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            &frames,
                            None,
                            w,
                            &ctes,
                            None,
                            Some(qwrite_from_ctx(
                                &mut *ctx.writes,
                                ctx.write_xid,
                                ctx.level,
                                ctx.default_toast_compression,
                            )),
                        )?;
                        if v != Value::Bool(true) {
                            continue;
                        }
                    }
                    let mut new_values = target_parent.clone();
                    for ((_, expr), &ci) in sets.iter().zip(plan.set_cols.iter()) {
                        let v = eval_dml_expr(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            &frames,
                            None,
                            expr,
                            &ctes,
                            None,
                            Some(qwrite_from_ctx(
                                &mut *ctx.writes,
                                ctx.write_xid,
                                ctx.level,
                                ctx.default_toast_compression,
                            )),
                        )?;
                        let (cname, ctype) = &meta_for_upsert.columns[ci];
                        new_values[ci] = coerce_value(v, ctype, cname)?;
                        // v0.85: positional record coercion for
                        // composite/domain-over-composite targets.
                        let comp = meta_for_upsert
                            .composite_types
                            .get(ci)
                            .and_then(|o| o.as_deref());
                        let assigned = std::mem::replace(&mut new_values[ci], Value::Null);
                        new_values[ci] = coerce_assign_composite(eng, assigned, comp)?;
                    }
                    // v0.71: PG19 forbids ON CONFLICT DO UPDATE from moving
                    // the row to a different partition (0A000). An
                    // unroutable result is likewise rejected: it would
                    // appear in a different partition than the original.
                    if partitioned_upsert {
                        let home: &str = if is_planned {
                            planned_leaf.get(&tid).expect("planned row has a home leaf")
                        } else {
                            &ctable
                        };
                        let new_leaf =
                            find_row_leaf(eng, ctx, table, &Row::new(new_values.clone()))?;
                        if new_leaf != home {
                            return Err(exec_err_detail(
                                "0A000",
                                "invalid ON UPDATE specification",
                                "The result tuple would appear in a different partition than the original tuple.",
                            ));
                        }
                    }
                    // v2.56: generated values are computed BEFORE
                    // the store image is snapshotted — the stored
                    // row must carry the computed cells (the
                    // RETURNING image always did; the store image
                    // was a stale pre-compute clone, so a later
                    // statement reading the stored generated cell
                    // saw the previous version's value).
                    let mut new_values = new_values;
                    compute_generated_columns(
                        eng,
                        ctx.snap,
                        ctx.own,
                        ctx.session,
                        ctx.role,
                        &meta_for_upsert,
                        &mut new_values,
                    )?;
                    // v2.53: timestamp typmod rounding at assignment.
                    apply_ts_typmods(&meta_for_upsert, &mut new_values);
                    // Store and index in conflict-target order.
                    let mut store_values: Vec<Value> = if partitioned_upsert {
                        let lu = &leaf_ctxs[&ctable];
                        remap_parent_to_leaf(&meta_for_upsert.columns, &lu.cols, &new_values)
                    } else {
                        new_values.clone()
                    };
                    // Same validations as a plain UPDATE row.
                    if let Some(vname) = eng.db.unique_violation(
                        &ctable,
                        &store_values,
                        Some(tid),
                        ctx.snap,
                        &ctx.all_xids,
                        ctx.session,
                    ) {
                        let vname = if partitioned_upsert {
                            leaf_constraint_name(eng, ctx, &ctable, &vname)
                        } else {
                            vname
                        };
                        return Err(exec_err(
                            "23505",
                            format!(
                                "duplicate key value violates unique constraint \"{}\"",
                                vname
                            ),
                        ));
                    }
                    check_row_constraints(
                        eng,
                        ctx.snap,
                        ctx.own,
                        ctx.session,
                        ctx.role,
                        &meta_for_upsert,
                        table,
                        &new_values,
                    )?;
                    check_fk_child_row(
                        eng,
                        ctx.snap,
                        ctx.own,
                        ctx.session,
                        &meta_for_upsert,
                        table,
                        &new_values,
                        &[],
                        Some(tid),
                    )?;
                    // v2.47: BEFORE UPDATE FOR EACH ROW triggers fire
                    // on the DO UPDATE image (PG19 ExecOnConflictUpdate
                    // runs ExecBRUpdateTriggers like a plain UPDATE);
                    // they never fired here before, so trigger-set
                    // columns kept their pre-update values in the
                    // stored row. A NULL return suppresses the update
                    // for this row. Partitioned targets are held back,
                    // mirroring the plain-UPDATE partitioned-parent
                    // hold (the image here is parent-ordered; the
                    // trigger path expects leaf order).
                    let mut new_values = new_values;
                    if !partitioned_upsert
                        && leaf_has_before_triggers(eng, ctx, &ctable, trig_event::UPDATE)
                    {
                        let set_col_names: Vec<String> =
                            sets.iter().map(|(n, _)| n.clone()).collect();
                        match fire_before_update_triggers(
                            eng,
                            ctx,
                            &ctable,
                            &meta_for_upsert.columns,
                            &target_parent[..],
                            &new_values[..],
                            &set_col_names,
                        )? {
                            Some(nv) => {
                                new_values = nv;
                                store_values = new_values.clone();
                            }
                            None => continue,
                        }
                    }
                    // v1.95: row-level security for the DO UPDATE path
                    // (PG19 rowsecurity.c ON CONFLICT block): the
                    // existing row must pass the UPDATE policies' USING
                    // group as a check (WCO_RLS_CONFLICT_CHECK — an
                    // error, not a skip), and the new row must pass
                    // the UPDATE WITH CHECK group.
                    {
                        let tdef = eng
                            .db
                            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                            .expect("target still visible")
                            .clone();
                        if tdef.rls_enabled {
                            let schema: Vec<QCol> = meta_for_upsert
                                .columns
                                .iter()
                                .map(|(n, ty)| QCol {
                                    qual: table.to_string(),
                                    name: n.clone(),
                                    ty: *ty,
                                    hidden: false,
                                    src_ord: 0,
                                })
                                .collect();
                            rls_check_using_as_check_ctx(
                                eng,
                                ctx,
                                &tdef,
                                table,
                                PolicyCmd::Update,
                                &schema,
                                &target_parent[..],
                            )?;
                            // v2.47: PG19 rowsecurity.c — for ON
                            // CONFLICT DO UPDATE the SELECT policies
                            // join as WithCheckOptions whenever any
                            // SELECT policy applies, not only with
                            // RETURNING: the arbiter inference reads
                            // the conflicting row under the SELECT
                            // policies, so an updated row the user
                            // could not see is a 42501 with or
                            // without RETURNING. (The zero-policy
                            // corner — PG19's false WCO would deny
                            // outright when an arbiter marks SELECT
                            // required — stays at the engine's
                            // long-standing baseline; see the v2.47
                            // scope notes.)
                            let also_select = !returning.is_empty()
                                || has_applicable_select_policy(
                                    eng, ctx.snap, ctx.own, &tdef, ctx.role,
                                );
                            rls_check_new_row_ctx(
                                eng,
                                ctx,
                                &tdef,
                                table,
                                PolicyCmd::Update,
                                also_select,
                                false,
                                &schema,
                                &new_values[..],
                            )?;
                        }
                    }
                    // prev xmax for the WAL undo record.
                    let prev_xmax: u64 = if is_planned {
                        0
                    } else {
                        let t = eng
                            .db
                            .find_table(&ctable, ctx.snap, &ctx.all_xids, ctx.session)
                            .expect("table still visible; engine lock held throughout");
                        t.rows[t.row_pos(tid).expect("conflict target still present")].xmax
                    };
                    // Refresh the same-statement key map when the key changed.
                    for (iname, kcols, nnd) in &arbiters {
                        let old_null = kcols.iter().any(|&c| target_values[c] == Value::Null);
                        let new_null = kcols.iter().any(|&c| store_values[c] == Value::Null);
                        if *nnd || !old_null {
                            key_map.remove(&(iname.clone(), arbiter_key(&target_values, kcols)));
                        }
                        if *nnd || !new_null {
                            key_map.insert((iname.clone(), arbiter_key(&store_values, kcols)), tid);
                        }
                    }
                    let new_values = Row::new(new_values);
                    // latest tracks the home-table order; updates carry
                    // their target table; RETURNING stays in target order.
                    let store_row = Row::new(store_values);
                    latest.insert(tid, store_row.clone());
                    updates.push((ctable.clone(), tid, prev_xmax, store_row));
                    ret_rows.push(new_values);
                    // v1.40: the new version id is allocated with the
                    // other update_ids below; record the fixup.
                    ret_prov_fixups.push((ret_prov.len(), updates.len() - 1));
                    ret_prov.push(RowProv {
                        qual: table.to_string(),
                        table: ctable.clone(),
                        row_id: u64::MAX,
                    });
                }
            }
        }
    } else {
        // No ON CONFLICT: every candidate is inserted.
        for values in &new_rows {
            let id = eng.alloc_row_id();
            let values = values.clone();
            inserts.push((id, values.clone()));
            ret_rows.push(values);
            // v1.40: the leaf is resolved by route_partition_inserts
            // below; `table` is overwritten with it.
            ret_prov.push(RowProv {
                qual: table.to_string(),
                table: table.to_string(),
                row_id: id,
            });
        }
    }
    let n = inserts.len() + updates.len() + doselect_out.len();
    // Every row inserted/updated below pushes exactly one WriteOp onto
    // ctx.writes; reserving for the known total up front avoids the
    // repeated grow-and-copy of pushing into it unsized (measured via
    // dhat on benches/profile_insert.py: this was the single largest
    // allocation site in the workload, ~26% of bytes allocated).
    ctx.writes.reserve(n);
    // v0.69: route to partition leaves if the target is partitioned.
    // (Statement-atomic: routing happens before any mutation.)
    let routed = route_partition_inserts(eng, ctx, table, &inserts)?;
    // v1.40: resolve the partition leaf holding each inserted row for
    // RETURNING system columns (`tableoid` reports the leaf, like PG).
    // Upsert DO UPDATE rows are not routed and keep their planned leaf.
    // Row-version ids are server-assigned counters, not attacker-
    // controlled input, and this map is rebuilt and fully probed once
    // per INSERT statement (one entry, one lookup, per row) — same
    // SipHash-is-overkill rationale as `Table::row_index`.
    let leaf_of: std::collections::HashMap<u64, &str, crate::fxhash::FxBuildHasher> = routed
        .iter()
        .flat_map(|(leaf, rows)| rows.iter().map(|(id, _)| (*id, leaf.as_str())))
        .collect();
    for rp in &mut ret_prov {
        if let Some(leaf) = leaf_of.get(&rp.row_id) {
            rp.table = leaf.to_string();
        }
    }
    // Apply inserts (versions, TOAST, index maintenance).
    for (leaf, leaf_inserts) in &routed {
        apply_row_inserts(eng, ctx, leaf, leaf_inserts)?;
    }
    // v2.09: AFTER INSERT FOR EACH ROW triggers (incl. deferred
    // constraint triggers, which queue instead of firing). Runs per
    // leaf with the leaf's columns; triggers defined on partitioned
    // ancestors apply too (trigger_defs_for_leaf).
    for (leaf, leaf_inserts) in &routed {
        if leaf_inserts.is_empty() {
            continue;
        }
        let leaf_cols: Vec<(String, ColType)> = {
            let t = eng
                .db
                .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("leaf still visible");
            t.columns.clone()
        };
        let pairs: Vec<(Option<Row>, Option<Row>)> = leaf_inserts
            .iter()
            .map(|(_, r)| (None, Some(r.clone())))
            .collect();
        fire_after_row_triggers(eng, ctx, leaf, &leaf_cols, trig_event::INSERT, &pairs, None)?;
    }
    // v2.72: plain-INSERT child-side FK checks, deferred to here —
    // after every leaf's AFTER INSERT row triggers have fired (see
    // the row-building site). The checked images are the final
    // stored rows (post-BEFORE-trigger), per routed leaf with the
    // leaf's own meta, the leaf batch as self_new (self-referencing
    // rows are also in storage by now). Cross-type keys are coerced
    // through their implicit casts inside the check wrapper.
    if upsert.is_none() {
        for (leaf, leaf_inserts) in &routed {
            if leaf_inserts.is_empty() {
                continue;
            }
            let leaf_meta = {
                let t = eng
                    .db
                    .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("leaf still visible");
                TableMeta::of(t)
            };
            if leaf_meta.fks.is_empty() {
                continue;
            }
            let self_new: Vec<Row> = leaf_inserts.iter().map(|(_, r)| r.clone()).collect();
            let mut write = Some(qwrite_from_ctx(
                &mut *ctx.writes,
                ctx.write_xid,
                ctx.level,
                ctx.default_toast_compression,
            ));
            for (_, row) in leaf_inserts.iter() {
                check_fk_child_row_coerced(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    &leaf_meta,
                    leaf,
                    &row[..],
                    &self_new,
                    None,
                    &mut write,
                )?;
            }
        }
    }
    // Apply DO UPDATEs: delete old version + insert new version.
    // Pre-allocate the new row ids (the table borrow below conflicts).
    // v0.71: each update carries its target table (the leaf, for a
    // partitioned target).
    let mut update_ids = Vec::with_capacity(updates.len());
    for _ in 0..updates.len() {
        update_ids.push(eng.alloc_row_id());
    }
    let mut indexed: Vec<(String, u64, Row, Row, Vec<u32>)> = Vec::with_capacity(updates.len());
    for ((utab, old_id, prev_xmax, new_values), new_id) in updates.iter().zip(update_ids) {
        let t = eng
            .db
            .find_table_mut(utab, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table still visible; engine lock held throughout");
        let pos = t
            .row_pos(*old_id)
            .expect("row version still present; engine lock held throughout");
        // v0.13: UpdateRow carries the old values for logical decoding.
        // v1.05: the old toast flags ride along too, for PG19 update
        // toast lifecycle (reuse unchanged pointers, delete the rest).
        let old_values = t.rows[pos].values.clone();
        let old_toast = t.rows[pos].toast.clone();
        t.rows[pos].xmax = ctx.write_xid;
        t.push_version(RowVersion::plain(new_id, new_values.clone(), ctx.write_xid));
        ctx.writes.push(WriteOp::UpdateRow {
            table: utab.clone(),
            old_id: *old_id,
            new_id,
            prev_xmax: *prev_xmax,
            old_values: old_values.clone(),
        });
        indexed.push((
            utab.clone(),
            new_id,
            new_values.clone(),
            old_values,
            old_toast,
        ));
    }
    // v1.05: TOAST the updated rows with PG19 update semantics —
    // unchanged columns reuse their toast pointers; superseded chunks
    // are deleted transactionally (not left for vacuum).
    for (utab, new_id, new_values, old_values, old_toast) in &indexed {
        toast_update_row(eng, ctx, utab, *new_id, old_values, old_toast, new_values)?;
    }
    for (utab, new_id, new_values, _, _) in &indexed {
        eng.db
            .index_insert_row(utab, *new_id, new_values, ctx.session);
    }
    // v1.40: fill in the new version ids for upsert DO UPDATE rows'
    // RETURNING provenance (allocated with the other update_ids).
    for (ret_idx, upd_idx) in &ret_prov_fixups {
        let (utab, new_id, _, _, _) = &indexed[*upd_idx];
        let rp = &mut ret_prov[*ret_idx];
        rp.table = utab.clone();
        rp.row_id = *new_id;
    }
    // v0.10: RETURNING.
    // v1.96: ON CONFLICT DO SELECT without RETURNING still returns
    // the selected rows (all columns) as the statement result.
    let star_items = [crate::sql::SelectItem::All];
    let (eff_returning, eff_rows): (&[crate::sql::SelectItem], Vec<(Row, RowProv)>) =
        if !returning.is_empty() {
            (
                returning,
                ret_rows
                    .iter()
                    .cloned()
                    .zip(ret_prov.iter().cloned())
                    .collect(),
            )
        } else if !doselect_out.is_empty() {
            (&star_items, doselect_out.clone())
        } else {
            (returning, Vec::new())
        };
    let (ret_cols, ret_out): (Vec<(String, ColType)>, Vec<Row>) = if eff_returning.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let (cols, returning_expanded) = describe_returning(
            eng,
            ctx.snap,
            ctx.own,
            ctx.session,
            table,
            alias.as_deref().unwrap_or(table),
            &[],
            eff_returning,
            false,
        )?;
        let schema: Vec<QCol> = meta_for_upsert
            .columns
            .iter()
            .map(|(n, ty)| QCol {
                qual: alias.clone().unwrap_or_else(|| table.to_string()),
                name: n.clone(),
                ty: *ty,

                hidden: false,
                src_ord: 0,
            })
            .collect();
        let mut out_rows = Vec::with_capacity(eff_rows.len());
        // v1.40: per-row provenance drives RETURNING system columns.
        for (values, rp) in eff_rows.iter().map(|(v, p)| (v, p)) {
            out_rows.push(Row::new(project_returning(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                &[(&schema, values)],
                std::slice::from_ref(rp),
                &returning_expanded,
                &ctes,
                Some(qwrite_from_ctx(
                    &mut *ctx.writes,
                    ctx.write_xid,
                    ctx.level,
                    ctx.default_toast_compression,
                )),
            )?));
        }
        (cols, out_rows)
    };
    Ok(ExecResult::Dml {
        tag: format!("INSERT 0 {}", n),
        columns: ret_cols,
        rows: ret_out,
    })
}

/// v0.22: UPDATE/DELETE graduated to full predicate expressions (see
/// `exec_update`/`exec_delete`); the legacy `WHERE col = literal`
/// matcher is retired. NULL never matches (SQL semantics), which the
/// expression evaluator already implements via three-valued logic.

/// v0.6: a row locked by another active transaction (SELECT ... FOR
/// UPDATE) cannot be written by us — fail fast with 40001 instead of
/// blocking, like Postgres' NOWAIT but without the wait option.
pub(crate) fn check_row_lock(
    eng: &Engine,
    table: &str,
    row_id: u64,
    own: u64,
) -> Result<(), ExecError> {
    if let Some(h) = eng.row_lock_holder(row_id) {
        if h != own && eng.txns.active.contains(&h) {
            return Err(exec_err(
                "40001",
                format!("could not obtain lock on row in relation \"{}\"", table),
            ));
        }
    }
    Ok(())
}

/// Write-write conflict check for UPDATE/DELETE/DROP: the version was
/// visible in our snapshot, but its `xmax` is now set by another
/// transaction that committed *after* our snapshot was taken. (If it had
/// committed before, the version would not be visible to us at all.)
/// REPEATABLE READ and SERIALIZABLE fail with 40001, like Postgres;
/// READ COMMITTED cannot reach this — its per-statement snapshot already
/// excludes such versions.
pub(crate) fn check_write_conflict(
    eng: &Engine,
    xmax: u64,
    level: IsolationLevel,
) -> Result<(), ExecError> {
    if xmax == 0 {
        return Ok(());
    }
    if eng.xid_committed(xmax) {
        // The row was deleted/updated by a transaction that committed
        // after our snapshot was taken. READ COMMITTED cannot reach this
        // (its per-statement snapshot already excludes such versions);
        // REPEATABLE READ and SERIALIZABLE fail with 40001, like Postgres.
        return match level {
            IsolationLevel::ReadCommitted => Ok(()),
            _ => Err(exec_err(
                "40001",
                "could not serialize access due to concurrent update",
            )),
        };
    }
    // xmax belongs to a concurrent *uncommitted* transaction: no row
    // locking in v0.5, so this is last-writer-wins (documented).
    Ok(())
}

// --- v0.70: partitioned UPDATE/DELETE ---------------------------------------
// In PostgreSQL, UPDATE/DELETE naming a partitioned table operate on every
// partition. This engine stores rows only in leaves, so a partitioned
// target expands to its leaf tables. Leaf rows are remapped to the parent's
// column order for WHERE/SET/RETURNING evaluation (leaves may reorder
// columns, e.g. ATTACH with a column list); storage, indexes, constraints
// and FK cascades use each leaf's own order and metadata. An UPDATE that
// changes the partition key moves the row: the old version is deleted from
// its leaf and the new version is inserted into the routed leaf.

/// Leaf tables under `root` with their column lists: every descendant
/// with no children of its own. Built on the SELECT path's
/// `collect_partition_leaves` traversal.
pub(crate) fn partition_leaves(
    eng: &Engine,
    ctx: &StmtCtx,
    root: &str,
) -> Vec<(String, Vec<(String, ColType)>)> {
    collect_partition_leaves(&eng.db, root, ctx.snap, ctx.own, ctx.session)
        .into_iter()
        .filter_map(|name| {
            eng.db
                .find_table(&name, ctx.snap, &ctx.all_xids, ctx.session)
                .map(|t| (name, t.columns.clone()))
        })
        .collect()
}

/// Reorder `values` from `from_cols` order into `to_cols` order, matching by
/// column name. Missing columns become NULL (defensive; PARTITION OF
/// children always carry the full column set).
pub(crate) fn reorder_row(
    from_cols: &[(String, ColType)],
    to_cols: &[(String, ColType)],
    values: &[Value],
) -> Vec<Value> {
    let pos: std::collections::HashMap<&str, usize> = from_cols
        .iter()
        .enumerate()
        .map(|(i, (n, _))| (n.as_str(), i))
        .collect();
    to_cols
        .iter()
        .map(|(n, _)| {
            pos.get(n.as_str())
                .and_then(|&i| values.get(i))
                .cloned()
                .unwrap_or(Value::Null)
        })
        .collect()
}

/// v2.43: DML target expansion for plain inheritance (PG19): the
/// named table plus every inheritance descendant (BFS over the live
/// `inherits` links), each with its own column list. Used by UPDATE
/// and DELETE when the statement has no ONLY. (SELECT scans have
/// always expanded this way; DML historically did not, so rows in
/// child tables survived a parent UPDATE/DELETE.)
pub(crate) fn inheritance_targets(
    eng: &Engine,
    ctx: &StmtCtx,
    table: &str,
) -> Vec<(String, Vec<(String, ColType)>)> {
    let mut out: Vec<(String, Vec<(String, ColType)>)> = Vec::new();
    let mut frontier: Vec<String> = vec![table.to_string()];
    while let Some(cur) = frontier.pop() {
        if out.iter().any(|(n, _)| n == &cur) {
            continue;
        }
        if let Some(t) = eng
            .db
            .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
        {
            out.push((cur.clone(), t.columns.clone()));
        }
        for (k, vs) in eng.db.tables.iter() {
            if vs
                .last()
                .is_some_and(|t| t.inherits.iter().any(|p| p == &cur))
                && !frontier.contains(k)
                && !out.iter().any(|(n, _)| n == k)
            {
                frontier.push(k.clone());
            }
        }
        // v2.43: session TEMP tables can be inheritance children
        // too (inherit.sql bar/bar2 UPDATE/DELETE propagation).
        if let Some(tm) = eng.db.temp_tables.get(&ctx.session) {
            for (k, t) in tm.iter() {
                if t.inherits.iter().any(|p| p == &cur)
                    && !frontier.contains(k)
                    && !out.iter().any(|(n, _)| n == k)
                {
                    frontier.push(k.clone());
                }
            }
        }
    }
    out
}

/// v2.19: UPDATE entry point — rules first (exec/rules.rs).
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_update(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    alias: &Option<String>,
    sets: &[(String, Expr)],
    from: &[FromItem],
    where_: &Option<Expr>,
    with: &[CteDef],
    returning: &[SelectItem],
    // v2.43: UPDATE ONLY — false expands over inheritance children.
    only: bool,
) -> Result<ExecResult, ExecError> {
    let out = match crate::exec::rules::try_fire_update(
        eng, ctx, table, alias, sets, from, where_, with, returning, only,
    ) {
        Some(r) => r,
        None => exec_update_inner(
            eng, ctx, table, alias, sets, from, where_, with, returning, only,
        ),
    };
    if let Ok(res) = &out {
        let n = pgstat_dml_count(res);
        if n > 0 {
            if let Some(key) = pgstat_count_key(eng, ctx, table) {
                // HOT iff no SET column is indexed (PG19
                // heap_update: a HOT chain stays on one page when
                // no indexed column changes).
                let set_cols: std::collections::HashSet<&str> =
                    sets.iter().map(|(c, _)| c.as_str()).collect();
                let mut indexed: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                // v2.34 fix: visible_index_defs() clones and sorts every
                // visible index in the whole database just to throw away
                // every entry not on `table`. Filter by table directly
                // instead (same idiom as storage.rs's per-table index
                // scans) so this hook's cost depends on the updated
                // table's own index count, not the schema's.
                // v2.49: only indexes the engine actually builds
                // and maintains (planner_usable btrees) can block a
                // HOT update. Catalog-only indexes (brin/gist/gin/
                // hash/spgist) never receive entries here, so they
                // cannot block HOT — PG agrees for BRIN, its
                // summarizing index (the stats suite's brin_hot
                // case: CREATE INDEX ... USING brin must not stop
                // pg_stat_get_tuples_hot_updated from counting).
                for ix in eng.db.indexes.values() {
                    if ix.def.table == table
                        && ix.def.planner_usable
                        && crate::storage::index_visible(&ix.def, ctx.snap, &[ctx.own])
                    {
                        indexed.extend(ix.def.col_names.iter().cloned());
                    }
                }
                if let Some(tm) = eng.db.temp_indexes.get(&ctx.session) {
                    for ix in tm.values() {
                        if ix.def.table == table && ix.def.planner_usable {
                            indexed.extend(ix.def.col_names.iter().cloned());
                        }
                    }
                }
                let hot = if set_cols.iter().any(|c| indexed.contains(*c)) {
                    0
                } else {
                    n
                };
                record_update(eng, ctx.session, ctx.own, &key, n, hot, 0);
            }
        }
    }
    out
}

/// v2.47: resolve a WHERE CURRENT OF target to the storage row id
/// of the LIVE version of the row at (cap_table, ctid offset). The
/// captured version may have been updated since the cursor fetched
/// it: follow the update chain (PG19's ctid chain / EvalPlanQual).
/// This transaction's journal pairs old/new ids exactly
/// (WriteOp::UpdateRow); a committed concurrent update is followed
/// only when its successor is unambiguous (the unique row whose
/// xmin is the captured version's xmax). A deleted row resolves to
/// None (the DML then affects 0 rows, like PG).
/// v2.55 finisher: relation-name form equality — the cursor
/// capture records the STORAGE KEY (schema-qualified since v2.55)
/// while statement targets and WriteOp records carry the name as
/// written. Leaf-to-leaf comparison bridges the forms; the row
/// identity itself comes from the captured (table, offset), never
/// from this check.
fn same_rel(a: &str, b: &str) -> bool {
    a == b || a.rsplit('.').next().unwrap_or(a) == b.rsplit('.').next().unwrap_or(b)
}

fn resolve_current_of_id(eng: &Engine, ctx: &StmtCtx, cap_table: &str, pos: u32) -> Option<u64> {
    let lt = eng
        .db
        .find_table(cap_table, ctx.snap, &ctx.all_xids, ctx.session)?;
    let first = lt.rows.get(pos as usize)?;
    let mut id = first.id;
    for _ in 0..10_000 {
        let mut next = None;
        let mut deleted = false;
        for w in ctx.writes.iter() {
            match w {
                WriteOp::UpdateRow {
                    table,
                    old_id,
                    new_id,
                    ..
                } if same_rel(table, cap_table) && *old_id == id => {
                    next = Some(*new_id);
                    break;
                }
                WriteOp::DeleteRow { table, row_id, .. }
                    if same_rel(table, cap_table) && *row_id == id =>
                {
                    deleted = true;
                    break;
                }
                _ => {}
            }
        }
        if deleted {
            return None;
        }
        match next {
            Some(n) => id = n,
            None => break,
        }
    }
    if id == first.id && first.xmax != 0 && !row_visible(first, ctx.snap, &ctx.all_xids) {
        let mut cands = lt.rows.iter().filter(|r| r.xmin == first.xmax);
        if let (Some(s), None) = (cands.next(), cands.next()) {
            id = s.id;
        }
    }
    Some(id)
}

pub(crate) fn exec_update_inner(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    alias: &Option<String>,
    sets: &[(String, Expr)],
    from: &[FromItem],
    where_: &Option<Expr>,
    with: &[CteDef],
    returning: &[SelectItem],
    only: bool,
) -> Result<ExecResult, ExecError> {
    // v2.36: DML on a foreign table reaches the wrapper (55000
    // for the handler-less wrappers modeled here).
    if let Some(e) = foreign_scan_error(&eng.db, table) {
        return Err(e);
    }
    // v2.65: restrict_nonsystem_relation_kind applies to every
    // view target (INSTEAD-trigger and auto-updatable alike).
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && eng.db.find_view(table, ctx.snap, ctx.own).is_some()
    {
        crate::exec::views::check_view_access_restricted(table)?;
    }
    // v2.14: UPDATE on a view with INSTEAD OF triggers.
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && !instead_triggers_for(eng, ctx, table, trig_event::UPDATE).is_empty()
    {
        return exec_update_view(eng, ctx, table, sets, from, where_, returning);
    }
    // v2.18: UPDATE on an auto-updatable view.
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && is_plain_view(eng, ctx, table)
    {
        return exec_update_auto_view(eng, ctx, table, alias, sets, from, where_, with, returning);
    }
    // v0.11: UPDATE needs UPDATE on each SET column — a table-level
    // grant or a column-level grant (like PostgreSQL).
    require_column_privs(
        eng,
        ctx,
        table,
        &sets.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
        crate::storage::PRIV_UPDATE,
        "UPDATE",
    )?;
    // v2.02: replica-identity guard for unpartitioned targets (PG19
    // CheckCmdReplicaIdentity at ModifyTable init — it fires even
    // when no row matches). Partitioned targets check their touched
    // leaves after planning, below.
    check_replica_identity_for(eng, ctx, table, true)?;
    // v2.47: WHERE CURRENT OF — the server validated the cursor and
    // installed its (table, ctid offset); resolve it to a row id once
    // the scan leaves are known (below).
    let current_of: Option<(String, u32)> = match where_ {
        Some(Expr::CurrentOf(name)) => Some(current_of_row().ok_or_else(|| {
            exec_err(
                "0A000",
                format!(
                    "WHERE CURRENT OF cursor \"{}\" is not supported in this context",
                    name
                ),
            )
        })?),
        _ => None,
    };
    // v1.96: columns READ by SET expressions / WHERE need SELECT
    // (PG19 ExecCheckRTEPerms selectedCols on the target relation).
    {
        let mut exprs: Vec<&Expr> = sets.iter().map(|(_, e)| e).collect();
        if let Some(w) = where_ {
            exprs.push(w);
        }
        check_dml_read_cols(eng, ctx, table, alias.as_deref(), &exprs, &[])?;
    }
    // v0.12: duplicate SET targets are 42701 in PostgreSQL
    // ("multiple assignments to same column"), not silently accepted.
    // v2.40: subscripted assignments to the same column compose
    // instead (check_dup_set_cols carries the exception).
    check_dup_set_cols(sets)?;
    // v2.38: PG19 raises "wrong number of array subscripts" at
    // ANALYSIS time when a subscripted assignment target descends
    // through a domain: for a column declared `somedomain[]` the
    // first subscript consumes the array level and any further
    // subscript would land on the domain itself, which assignment
    // indirection rejects — even when no row matches (the runtime
    // path in __jsonb_subscript_assign never gets to run).
    {
        let tbl = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session);
        if let Some(t) = tbl {
            for (colname, expr) in sets {
                let Expr::Func { name, args } = expr else {
                    continue;
                };
                if name != "__jsonb_subscript_assign" {
                    continue;
                }
                let Some(Expr::ArrayCtor { elems, .. }) = args.get(1) else {
                    continue;
                };
                if elems.len() <= 1 {
                    continue;
                }
                let Some(ci) = t.columns.iter().position(|(n, _)| n == colname) else {
                    continue;
                };
                if t.domain_elem.get(ci).copied().unwrap_or(false)
                    && t.domain_types.get(ci).map(|d| d.is_some()).unwrap_or(false)
                {
                    return Err(exec_err("2202E", "wrong number of array subscripts"));
                }
            }
        }
    }
    // v1.20: PostgreSQL rejects UPDATE...FROM when the target's
    // effective range name reappears among the FROM items (42712
    // "table name specified more than once"). v2.37 correction: PG19
    // checkNameSpaceConflicts keys on the aliasname (explicit alias
    // else relation name), so an aliased self-join is legal; the
    // unaliased form (e.g. `update xx1 ... from xx1, lateral ...`)
    // still errors. Note: parse_from folds comma-separated items
    // into a single Cross Join, so walk the Join tree for Table items.
    if !from.is_empty() {
        // v2.37: PG19 checkNameSpaceConflicts keys the conflict on
        // the effective range name (explicit alias, else the bare
        // relation name) — `UPDATE t2 t2_1 ... FROM t2 t2_2` is
        // legal; only a repeated effective name is 42712.
        fn collect_table_names(item: &FromItem, out: &mut Vec<String>) {
            match item {
                FromItem::Table { name, alias, .. } => {
                    out.push(
                        alias
                            .clone()
                            .unwrap_or_else(|| name.rsplit('.').next().unwrap_or(name).to_string())
                            .to_lowercase(),
                    );
                }
                FromItem::Join { left, right, .. } => {
                    collect_table_names(left, out);
                    collect_table_names(right, out);
                }
                _ => {}
            }
        }
        let target = alias
            .clone()
            .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table).to_string())
            .to_lowercase();
        let mut names = Vec::new();
        for item in from {
            collect_table_names(item, &mut names);
        }
        for from_name in names {
            if from_name.eq_ignore_ascii_case(&target) {
                return Err(exec_err(
                    "42712",
                    format!("table name \"{}\" specified more than once", from_name),
                ));
            }
        }
    }
    // v0.10: WITH materialization; the CTEs are visible to subqueries in
    // SET/WHERE and in the RETURNING list.
    let ctes = materialize_dml_ctes(eng, &mut *ctx, with)?;
    // v0.89: statement-local UPDATE overlay — rows already planned by
    // this UPDATE, as (destination leaf table, row-version id, new
    // values in destination order). Volatile SQL function bodies called
    // from SET/WHERE see these instead of the statement snapshot
    // (PG19); stable/immutable functions and plain subqueries do not.
    // This is a plan, not a mutation: storage is untouched until the
    // whole UPDATE validates, so statement atomicity is preserved.
    let pending: Rc<RefCell<Vec<(String, u64, Row)>>> = Rc::new(RefCell::new(Vec::new()));
    // Plan first (validate + conflict-check), mutate after: a failed
    // UPDATE leaves no trace (statement atomicity).
    // v0.70: a partitioned target expands to its leaves. The plan holds
    // in-place updates as (dst leaf, old id, prev xmax, new values in dst
    // order); rows whose partition key changed are planned as moves
    // (src leaf, old id, prev xmax, dst leaf, new values in dst order).
    // `ret_new` carries every new row in parent order for RETURNING.
    let (plan, moves, ret_new, ret_old, ret_from, ret_prov_ids, from_schema): (
        Vec<(String, u64, u64, Row)>,
        Vec<(String, u64, u64, String, Row)>,
        Vec<Row>,
        // v2.56: pre-update images in parent order, parallel to
        // ret_new (RETURNING old.*).
        Vec<Row>,
        Vec<Option<Row>>,
        // v1.40: (old row id, destination leaf) per ret_new row.
        Vec<(u64, String)>,
        Option<Vec<QCol>>,
    ) = {
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?;
        let meta = TableMeta::of(t);
        let partitioned = t.partition.is_some();
        let pinfo = t.partition.clone();
        let set_cols: Vec<usize> = sets
            .iter()
            .map(|(name, _)| {
                meta.column_index(name).ok_or_else(|| {
                    exec_err(
                        "42703",
                        format!(
                            "column \"{}\" of relation \"{}\" does not exist",
                            name, table
                        ),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        // v2.03: PG19 — a generated column can only be updated to
        // DEFAULT (428C9); the value is always computed.
        // v2.56: SET gen = DEFAULT is exactly that legal form —
        // skip it here (the assignment evaluates to the computed
        // value downstream, like the identity guard below).
        for ((name, expr), &ci) in sets.iter().zip(set_cols.iter()) {
            if meta.gen_cols.get(ci).is_some_and(|g| g.is_some()) && !is_bare_default_expr(expr) {
                return Err(exec_err(
                    "428C9",
                    format!("column \"{}\" can only be updated to DEFAULT", name),
                ));
            }
        }
        // v2.28: PG19 — a GENERATED ALWAYS identity column can only
        // be updated to DEFAULT (428C9); BY DEFAULT is unrestricted.
        for ((name, expr), &ci) in sets.iter().zip(set_cols.iter()) {
            if meta.identity.get(ci).copied().unwrap_or(0) == b'a' && !is_bare_default_expr(expr) {
                return Err(exec_err(
                    "428C9",
                    format!("column \"{}\" can only be updated to DEFAULT", name),
                ));
            }
        }
        let columns = meta.columns.clone();
        // v2.38-fix: the parser's subscript-assignment desugar is
        // type-blind — it emits `__jsonb_subscript_assign` for every
        // subscripted SET target — but PG dispatches subscript
        // assignment on the TARGET column's type. Rename the builtin
        // to `__array_subscript_assign` for plain ARRAY columns here,
        // where the column types are known, so a NULL array base takes
        // the array path (empty-array substitution, with the 22004
        // NULL-subscript check firing first) instead of building a
        // jsonb document that fails assignment coercion with a bogus
        // 42804 — and so the NULL-subscript error is not lost when
        // the row's array value is NULL.
        let sets_owned: Vec<(String, Expr)> = sets
            .iter()
            .zip(set_cols.iter())
            .map(|((name, expr), &ci)| {
                let expr = match expr {
                    Expr::Func { name: fname, args }
                        if fname == "__jsonb_subscript_assign"
                            && matches!(columns[ci].1, ColType::Array(_)) =>
                    {
                        Expr::Func {
                            name: "__array_subscript_assign".to_string(),
                            args: args.clone(),
                        }
                    }
                    // v2.44: point targets take the fixed-length
                    // subscripting path (indices 0/1 = x/y).
                    Expr::Func { name: fname, args }
                        if fname == "__jsonb_subscript_assign"
                            && matches!(columns[ci].1, ColType::Point) =>
                    {
                        Expr::Func {
                            name: "__point_subscript_assign".to_string(),
                            args: args.clone(),
                        }
                    }
                    e => e.clone(),
                };
                (name.clone(), expr)
            })
            .collect();
        // v2.40: compose repeated subscripted assignments to the
        // same column (each applies to the previous one's result).
        let sets_owned = compose_subscript_sets(&sets_owned);
        let sets: &[(String, Expr)] = &sets_owned;
        // v0.85: composite type names for positional record coercion on
        // UPDATE assignment.
        let composite_types = meta.composite_types.clone();
        // v0.22: the target table name is the qualifier (was empty), so
        // `tbl.col` references resolve in SET and WHERE, as in PostgreSQL.
        // v0.76: an alias makes it the visible qualifier (PG's alias clause).
        let qual = alias.as_deref().unwrap_or(table);
        let schema: Vec<QCol> = columns
            .iter()
            .map(|(n, ty)| QCol {
                qual: qual.to_string(),
                name: n.clone(),
                ty: *ty,

                hidden: false,
                src_ord: 0,
            })
            .collect();
        // Copy the visible rows' data out; the borrow of `t` ends here so
        // SET expressions can run against `eng` below. v0.70: a
        // partitioned target scans every leaf; rows are remapped to the
        // parent's column order so the parent-qualified schema evaluates
        // correctly (leaves may reorder columns).
        let mut vis: Vec<(String, Vec<(String, ColType)>, u64, u64, Row, Row)> = Vec::new();
        // v0.70: the tables to scan — every leaf for a partitioned
        // target, else the named table itself.
        let leaves: Vec<(String, Vec<(String, ColType)>)> = if partitioned {
            let mut ls = partition_leaves(eng, ctx, table);
            if ls.is_empty() {
                ls.push((table.to_string(), columns.clone()));
            }
            ls
        } else if only {
            vec![(table.to_string(), columns.clone())]
        } else {
            // v2.43: plain inheritance expansion (PG19).
            inheritance_targets(eng, ctx, table)
        };
        // Leaf column orders, for routing and remapping below.
        let leaf_cols_of = leaves.clone();
        // v2.47: resolve WHERE CURRENT OF to the live row id (the
        // captured version may have been updated since the fetch).
        let current_of_id: Option<u64> = current_of.as_ref().and_then(|(cap_table, pos)| {
            if !leaves.iter().any(|(leaf, _)| same_rel(leaf, cap_table)) {
                return None;
            }
            resolve_current_of_id(eng, ctx, cap_table, *pos)
        });
        for (leaf, leaf_cols) in &leaves {
            let lt = eng
                .db
                .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("leaf still visible; engine lock held throughout");
            for r in lt
                .rows
                .iter()
                .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
            {
                let pv = if *leaf == table {
                    r.values.clone()
                } else {
                    Row::new(reorder_row(leaf_cols, &columns, &r.values))
                };
                vis.push((
                    leaf.clone(),
                    leaf_cols.clone(),
                    r.id,
                    r.xmax,
                    pv,
                    r.values.clone(),
                ));
            }
        }
        // v1.95: row-level security — the target's UPDATE USING group
        // (plus the SELECT group when the statement requires SELECT
        // perms: a WHERE clause or RETURNING, rowsecurity.c) filters
        // the candidate rows; invisible rows are simply not updated.
        {
            let tdef = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("target still visible")
                .clone();
            if tdef.rls_enabled {
                let mut cmds = vec![PolicyCmd::Update];
                if where_.is_some() || !returning.is_empty() {
                    cmds.push(PolicyCmd::Select);
                }
                let mut lock_ids = Vec::new();
                let mut q = Q {
                    eng: &mut *eng,
                    snap: ctx.snap,
                    own: ctx.own,
                    all_xids: ctx.all_xids.clone(),
                    session: ctx.session,
                    role: ctx.role,
                    read_only: ctx.read_only,
                    depth: 0,
                    lock_ids: &mut lock_ids,
                    ctes: ctes.clone(),
                    wctx: None,
                    srf_vals: Vec::new(),
                    grouping_union: None,
                    grouping_frame: Vec::new(),
                    priv_scopes: Vec::new(),
                    priv_role_override: None,
                    hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                    immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                    plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                    hashed_in: Rc::new(RefCell::new(Vec::new())),
                    pending_updates: None,
                    write: Some(qwrite_from_ctx(
                        &mut *ctx.writes,
                        ctx.write_xid,
                        ctx.level,
                        ctx.default_toast_compression,
                    )),
                };
                if let Some(groups) = rls_visibility_groups(&mut q, &tdef, table, &cmds)? {
                    let mut kept = Vec::with_capacity(vis.len());
                    for entry in vis {
                        // v2.47: provenance for system-column quals.
                        let prov = RowProv {
                            qual: schema
                                .first()
                                .map(|c| c.qual.clone())
                                .unwrap_or_else(|| table.to_string()),
                            table: entry.0.clone(),
                            row_id: entry.2,
                        };
                        if rls_row_visible(&mut q, table, &schema, &entry.4, &groups, Some(prov))? {
                            kept.push(entry);
                        }
                    }
                    vis = kept;
                }
            }
        }
        let mut plan: Vec<(String, u64, u64, Row)> = Vec::new();
        let mut moves: Vec<(String, u64, u64, String, Row)> = Vec::new();
        let mut ret_new: Vec<Row> = Vec::new();
        let mut ret_old: Vec<Row> = Vec::new();
        // v1.40: (old row id, destination leaf) per ret_new row, for
        // RETURNING system columns. The new version id is allocated
        // in the apply loop below.
        let mut ret_prov_ids: Vec<(u64, String)> = Vec::new();
        // v0.76: UPDATE ... FROM — build the FROM items once (like SELECT's
        // FROM and DELETE's USING). Each target row is tested against the
        // cross product; SET/WHERE/RETURNING see the combined scopes with
        // the target frame last (unqualified refs resolve to the target).
        let from_data: Option<(Vec<QCol>, Vec<QRow>)> = if from.is_empty() {
            None
        } else {
            let mut lock_ids = Vec::new();
            let mut q = Q {
                eng: &mut *eng,
                snap: ctx.snap,
                own: ctx.own,
                all_xids: ctx.all_xids.clone(),
                session: ctx.session,
                role: ctx.role,
                read_only: ctx.read_only,
                depth: 0,
                lock_ids: &mut lock_ids,
                ctes: ctes.clone(),
                wctx: None,
                srf_vals: Vec::new(),
                grouping_union: None,
                grouping_frame: Vec::new(),
                priv_scopes: Vec::new(),
                priv_role_override: None,
                hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                hashed_in: Rc::new(RefCell::new(Vec::new())),
                pending_updates: None,
                write: Some(qwrite_from_ctx(
                    &mut *ctx.writes,
                    ctx.write_xid,
                    ctx.level,
                    ctx.default_toast_compression,
                )),
            };
            let (fschema, frows) =
                build_from(&mut q, &[], from, None, false, false, false, None, None)?;
            Some((fschema, frows))
        };
        // For RETURNING with FROM: the FROM row used for each updated target
        // row, parallel to `ret_new` (None when no FROM clause).
        let mut ret_from: Vec<Option<Row>> = Vec::new();
        // (leaf, old values in leaf order) parallel to `plan`, for the FK
        // cascade below.
        let mut old_leaf_vals: Vec<(String, Row)> = Vec::new();
        // (src leaf, old values in src order) parallel to `moves`.
        let mut move_old_vals: Vec<(String, Row)> = Vec::new();
        // New values (with row id) per destination leaf, for
        // self-referencing FK child checks.
        let mut new_by_dst: std::collections::HashMap<String, Vec<(u64, Row)>> =
            std::collections::HashMap::new();
        // SET expressions are evaluated with a scratch query context;
        // subqueries in SET correlate to the row being updated.
        for (leaf, leaf_cols, id, xmax, values, leaf_row) in &vis {
            check_write_conflict(eng, *xmax, ctx.level)?;
            // v0.76: UPDATE ... FROM — test each target row against the
            // FROM cross product. The SET expressions evaluate against the
            // matching combination; if several FROM rows match, the last
            // one wins (PG picks an arbitrary match; we take the last for
            // determinism). Without FROM, the old single-scope logic runs.
            let (row_matches, from_row): (bool, Option<Row>) = match &from_data {
                None => {
                    // v0.22: full predicate expression (was `col = literal`
                    // only). NULL or false skips the row, like SELECT's WHERE.
                    let m = match where_ {
                        None => true,
                        // v2.47: WHERE CURRENT OF matches exactly the
                        // cursor's row.
                        Some(Expr::CurrentOf(_)) => current_of_id == Some(*id),
                        Some(pred) => {
                            let v = eval_update_expr(
                                eng,
                                ctx.snap,
                                ctx.own,
                                ctx.session,
                                ctx.role,
                                &schema,
                                values,
                                pred,
                                &ctes,
                                Some(pending.clone()),
                                Some(qwrite_from_ctx(
                                    &mut *ctx.writes,
                                    ctx.write_xid,
                                    ctx.level,
                                    ctx.default_toast_compression,
                                )),
                            )?;
                            v == Value::Bool(true)
                        }
                    };
                    (m, None)
                }
                Some((fschema, frows)) => {
                    let mut matched = false;
                    let mut last_frow: Option<Row> = None;
                    for frow in frows {
                        let m = match where_ {
                            None => true,
                            // v2.47: WHERE CURRENT OF ignores the
                            // FROM row; the cursor's row decides.
                            Some(Expr::CurrentOf(_)) => current_of_id == Some(*id),
                            Some(pred) => {
                                // v0.76: combine FROM + target into a single
                                // schema so unqualified refs resolve to
                                // either (FROM first, then target).
                                let mut cschema = fschema.clone();
                                cschema.extend(schema.iter().cloned());
                                let mut cvalues = frow.cells.clone().into_cells();
                                cvalues.extend(values.iter().cloned());
                                let v = eval_update_expr(
                                    eng,
                                    ctx.snap,
                                    ctx.own,
                                    ctx.session,
                                    ctx.role,
                                    &cschema,
                                    &cvalues,
                                    pred,
                                    &ctes,
                                    Some(pending.clone()),
                                    Some(qwrite_from_ctx(
                                        &mut *ctx.writes,
                                        ctx.write_xid,
                                        ctx.level,
                                        ctx.default_toast_compression,
                                    )),
                                )?;
                                v == Value::Bool(true)
                            }
                        };
                        if m {
                            matched = true;
                            last_frow = Some(frow.cells.clone());
                        }
                    }
                    (matched, last_frow)
                }
            };
            if !row_matches {
                continue;
            }
            // Only rows we actually write conflict with FOR UPDATE locks —
            // merely scanning a locked row is fine, like Postgres.
            check_row_lock(eng, leaf, *id, ctx.own)?;
            let mut new_values = values.to_vec();
            for ((_, expr), &ci) in sets.iter().zip(set_cols.iter()) {
                // v2.28: `SET col = DEFAULT` (PG19): the parser
                // leaves DEFAULT as a bare column ref; substitute the
                // column's default (nextval for identity/serial).
                if is_bare_default_expr(expr) {
                    let (cname, ctype) = &columns[ci];
                    let dd = domain_default(eng, &meta, ci).cloned();
                    let v = match meta.defaults[ci].as_ref().or(dd.as_ref()) {
                        Some(d) => eval_default(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            d,
                            ctype,
                            cname,
                        )?,
                        None => Value::Null,
                    };
                    new_values[ci] = coerce_value(v, ctype, cname)?;
                    let comp = composite_types.get(ci).and_then(|o| o.as_deref());
                    let assigned = std::mem::replace(&mut new_values[ci], Value::Null);
                    new_values[ci] = coerce_assign_composite(eng, assigned, comp)?;
                    continue;
                }
                let v = match &from_data {
                    None => eval_update_expr(
                        eng,
                        ctx.snap,
                        ctx.own,
                        ctx.session,
                        ctx.role,
                        &schema,
                        values,
                        expr,
                        &ctes,
                        Some(pending.clone()),
                        Some(qwrite_from_ctx(
                            &mut *ctx.writes,
                            ctx.write_xid,
                            ctx.level,
                            ctx.default_toast_compression,
                        )),
                    )?,
                    Some((fschema, _)) => {
                        let frow = from_row.as_ref().expect("matched row has FROM data");
                        // v0.76: combined schema (FROM first, then target).
                        let mut cschema = fschema.clone();
                        cschema.extend(schema.iter().cloned());
                        let mut cvalues = frow.clone().into_cells();
                        cvalues.extend(values.iter().cloned());
                        eval_update_expr(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            &cschema,
                            &cvalues,
                            expr,
                            &ctes,
                            Some(pending.clone()),
                            Some(qwrite_from_ctx(
                                &mut *ctx.writes,
                                ctx.write_xid,
                                ctx.level,
                                ctx.default_toast_compression,
                            )),
                        )?
                    }
                };
                let (cname, ctype) = &columns[ci];
                new_values[ci] = coerce_value(v, ctype, cname)?;
                // v0.85: positional record coercion for
                // composite/domain-over-composite targets.
                let comp = composite_types.get(ci).and_then(|o| o.as_deref());
                let assigned = std::mem::replace(&mut new_values[ci], Value::Null);
                new_values[ci] = coerce_assign_composite(eng, assigned, comp)?;
            }
            // v2.53: timestamp typmod rounding at assignment.
            apply_ts_typmods(&meta, &mut new_values);
            // v0.70: route the new row through the partitioned target. A
            // changed partition key moves the row to another leaf
            // (delete old version + insert new), like PostgreSQL.
            // v2.20: that routing is only for partitioned roots and
            // sub-partitioned intermediates. A direct UPDATE on a
            // leaf partition cannot move the row (PG19
            // ExecPartitionCheck): the new image must satisfy the
            // leaf's whole bound chain — for a DEFAULT leaf, no
            // explicit sibling may accept it — else 23514 "violates
            // partition constraint". The old code called
            // find_partition_leaf with the leaf as root; a leaf has
            // no children, so EVERY direct leaf update with a
            // matched row failed 23514 "no partition of relation
            // \"<leaf>\" found" (update.sql part_def / list_default).
            // An intermediate target's new image must likewise still
            // satisfy the intermediate's own ancestor bound chain
            // before routing within its subtree.
            let (dst, dst_cols) = if partitioned {
                let p = pinfo.as_ref().expect("partitioned target keeps its info");
                let dl = route_dml_destination(eng, ctx, table, p, &columns, &new_values)?;
                let dc = leaf_cols_of
                    .iter()
                    .find(|(n, _)| n == &dl)
                    .map(|(_, c)| c.clone())
                    .unwrap_or_else(|| columns.clone());
                (dl, dc)
            } else {
                (leaf.clone(), leaf_cols.clone())
            };
            let new_dst = if !partitioned && dst == *leaf {
                // v2.43: an inheritance child's row carries columns
                // the parent does not have; overlay the updated
                // parent columns onto the child's original row
                // instead of reorder_row's NULL fill. (For the plain
                // single-table case this is the identity.)
                let mut base = leaf_row.to_vec();
                for (ci, (cname, _)) in columns.iter().enumerate() {
                    if let Some(pos) = dst_cols.iter().position(|(n, _)| n == cname) {
                        if pos < base.len() {
                            base[pos] = new_values[ci].clone();
                        }
                    }
                }
                base
            } else {
                reorder_row(&columns, &dst_cols, &new_values)
            };
            let dst_meta = {
                let dt = eng
                    .db
                    .find_table(&dst, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("destination leaf visible; engine lock held throughout");
                TableMeta::of(dt)
            };
            // v2.07: the against-table UNIQUE check for this row runs
            // after the plan loop (below), judged against the
            // statement's final image — see there.
            // v2.03: generated columns re-materialize on update.
            let mut new_dst = new_dst;
            compute_generated_columns(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                &dst_meta,
                &mut new_dst,
            )?;
            // v2.53: timestamp typmod rounding at assignment.
            apply_ts_typmods(&dst_meta, &mut new_dst);
            // v0.9: NOT NULL + CHECK on the new row (destination metadata).
            check_row_constraints(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                &dst_meta,
                &dst,
                &new_dst,
            )?;
            new_by_dst
                .entry(dst.clone())
                .or_default()
                .push((*id, Row::new(new_dst.clone())));
            ret_new.push(Row::new(new_values.clone()));
            // v2.56: the pre-update image, in target column order.
            ret_old.push(Row::new(values.to_vec()));
            // v1.40: `dst` is the leaf holding the new version (the
            // source `leaf` when the row does not move).
            ret_prov_ids.push((*id, dst.clone()));
            // v0.76: remember the FROM row for RETURNING (None without FROM).
            ret_from.push(from_row.clone());
            let old_src = if partitioned {
                Row::new(reorder_row(&columns, leaf_cols, &values.to_vec()))
            } else {
                leaf_row.clone()
            };
            if dst == *leaf {
                old_leaf_vals.push((leaf.clone(), old_src));
                // v0.89: record the planned row in the statement-local
                // overlay so volatile function bodies later in this
                // UPDATE see it (PG19); nothing is written yet.
                pending
                    .borrow_mut()
                    .push((leaf.clone(), *id, Row::new(new_dst.clone())));
                plan.push((leaf.clone(), *id, *xmax, Row::new(new_dst)));
            } else {
                move_old_vals.push((leaf.clone(), old_src));
                // v0.89: same for rows moving between partitions,
                // keyed by the destination leaf.
                pending
                    .borrow_mut()
                    .push((dst.clone(), *id, Row::new(new_dst.clone())));
                moves.push((leaf.clone(), *id, *xmax, dst, Row::new(new_dst)));
            }
        }
        // v2.55: PG19 ExecCrossPartitionUpdate — a cross-partition
        // move is refused (0A000) when a foreign key points DIRECTLY
        // at a non-root ancestor of the source leaf (the ancestor's
        // own RI triggers cannot be fired for the move).
        if !moves.is_empty() {
            let root_key = eng.db.table_storage_key(table);
            let mut checked_srcs: Vec<&str> = Vec::new();
            for (src, _, _, _, _) in &moves {
                if checked_srcs.contains(&src.as_str()) {
                    continue;
                }
                checked_srcs.push(src.as_str());
                // Ancestors of src, nearest first, excluding the root.
                let mut cur = src.clone();
                for _ in 0..10_000 {
                    let Some(par) = eng
                        .db
                        .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
                        .and_then(|t| t.partition.as_ref())
                        .and_then(|p| p.parent.clone())
                    else {
                        break;
                    };
                    let par_key = eng.db.table_storage_key(&par);
                    if par_key == root_key {
                        break;
                    }
                    let pointed = eng.db.tables.values().any(|vs| {
                        vs.iter()
                            .find(|v| crate::storage::table_visible(v, ctx.snap, &ctx.all_xids))
                            .is_some_and(|t| {
                                t.fks
                                    .iter()
                                    .any(|f| eng.db.table_storage_key(&f.ref_table) == par_key)
                            })
                    });
                    if pointed {
                        let leaf_of = |s: &str| s.rsplit('.').next().unwrap_or(s).to_string();
                        let mut e = exec_err(
                            "0A000",
                            "cannot move tuple across partitions when a non-root ancestor of the source partition is directly referenced in a foreign key",
                        );
                        e.detail = Some(format!(
                            "A foreign key points to ancestor \"{}\" but not the root ancestor \"{}\".",
                            leaf_of(&par),
                            leaf_of(table)
                        ));
                        e.hint = Some(format!(
                            "Consider defining the foreign key on table \"{}\".",
                            leaf_of(table)
                        ));
                        return Err(e);
                    }
                    cur = par;
                }
            }
        }
        // v0.9: parent-side FK actions (RESTRICT / CASCADE / SET NULL /
        // SET DEFAULT), planned before any mutation. Grouped by the leaf
        // holding the old version; moves plan their delete side.
        let mut cascade = FkCascade::default();
        {
            let mut by_src: std::collections::HashMap<&str, Vec<(u64, Row, Option<Row>)>> =
                std::collections::HashMap::new();
            for ((_, id, _, nv), (src, ov)) in plan.iter().zip(old_leaf_vals.iter()) {
                by_src
                    .entry(src.as_str())
                    .or_default()
                    .push((*id, ov.clone(), Some(nv.clone())));
            }
            // v2.55: destination leaf per moved row id, for
            // plan_fk_cascade's per-FK move semantics (a move out
            // of an FK's referenced relation is a delete there).
            let move_dsts: Vec<(u64, String)> = moves
                .iter()
                .map(|(_, id, _, dst, _)| (*id, dst.clone()))
                .collect();
            for ((src, id, _, dst, nv), (_, ov)) in moves.iter().zip(move_old_vals.iter()) {
                // v2.55: a cross-partition move is an UPDATE for RI
                // purposes (PG19 fires the ON UPDATE actions with
                // the row's new image in its new leaf), NOT a
                // delete. Passing None made plan_fk_cascade apply
                // the ON DELETE actions and the referencing rows
                // vanished (fkpart11). Re-express the destination
                // image in the source leaf's column layout.
                let src_cols = leaf_cols_of
                    .iter()
                    .find(|(n, _)| n == src)
                    .map(|(_, c)| c.clone());
                let dst_cols = leaf_cols_of
                    .iter()
                    .find(|(n, _)| n == dst)
                    .map(|(_, c)| c.clone());
                let new_src = match (src_cols, dst_cols) {
                    (Some(sc), Some(dc)) => Row::new(reorder_row(&dc, &sc, &nv[..])),
                    _ => nv.clone(),
                };
                by_src
                    .entry(src.as_str())
                    .or_default()
                    .push((*id, ov.clone(), Some(new_src)));
            }
            for (src, changed) in &by_src {
                let src_meta = {
                    let st = eng
                        .db
                        .find_table(src, ctx.snap, &ctx.all_xids, ctx.session)
                        .expect("source leaf visible; engine lock held throughout");
                    TableMeta::of(st)
                };
                plan_fk_cascade(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    ctx.level,
                    src,
                    &src_meta,
                    changed,
                    0,
                    &mut cascade,
                    &move_dsts,
                )?;
            }
        }
        // v0.9: child-side FK checks for the new rows, per destination
        // leaf. Self-references see the statement's own new versions;
        // each row's old version is excluded from the parent scan.
        // v2.15: the checks run AFTER parent-side planning and judge
        // each row's FINAL image (primary update composed with any
        // RI cascade update targeting it) — a self-referential
        // ON UPDATE CASCADE row is only consistent in its final
        // image (bug #6268 shape: SET a=123 moves b along).
        for (dst, new_rows) in &new_by_dst {
            let dst_meta = {
                let dt = eng
                    .db
                    .find_table(dst, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("destination leaf visible; engine lock held throughout");
                TableMeta::of(dt)
            };
            let self_new: Vec<Row> = new_rows
                .iter()
                .map(|(rid, nv)| {
                    cascade
                        .planned_values(dst, *rid)
                        .unwrap_or_else(|| nv.clone())
                })
                .collect();
            for (rid, nv) in new_rows {
                let fin = cascade
                    .planned_values(dst, *rid)
                    .unwrap_or_else(|| nv.clone());
                check_fk_child_row(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    &dst_meta,
                    dst,
                    &fin,
                    &self_new,
                    Some(*rid),
                )?;
            }
        }
        // v2.07: UNIQUE enforcement against each destination's indexes,
        // judged against the statement's FINAL image (PG19): every old
        // version this statement replaces — planned updates on the
        // leaf plus rows moved OUT of it — is excluded, so a key-shift
        // like `UPDATE t SET i = i+1` passes; new-vs-new conflicts are
        // the pairwise check below. Violations on currently-deferred
        // constraints queue for commit-time revalidation instead of
        // erroring at the statement.
        {
            let mut dst_rows: HashMap<&str, Vec<&Row>> = HashMap::new();
            let mut dst_excl: HashMap<&str, Vec<u64>> = HashMap::new();
            for (dst, id, _, nv) in &plan {
                dst_rows.entry(dst.as_str()).or_default().push(nv);
                dst_excl.entry(dst.as_str()).or_default().push(*id);
            }
            for (src, id, _, dst, nv) in &moves {
                dst_rows.entry(dst.as_str()).or_default().push(nv);
                dst_excl.entry(src.as_str()).or_default().push(*id);
            }
            for (dst, rows) in &dst_rows {
                let excl = dst_excl.get(dst).map(|v| v.as_slice()).unwrap_or(&[]);
                for nv in rows {
                    let violated = eng.db.unique_violations_all_multi(
                        dst,
                        nv,
                        excl,
                        ctx.snap,
                        &ctx.all_xids,
                        ctx.session,
                    );
                    resolve_unique_violations(eng, ctx, dst, violated)?;
                }
                // v2.31: WITHOUT OVERLAPS exclusion check against
                // the destination's final image.
                let batch: Vec<Vec<Value>> = rows.iter().map(|r| r[..].to_vec()).collect();
                crate::exec::indexes::check_without_overlaps_batch(
                    eng,
                    dst,
                    &batch,
                    excl,
                    ctx.snap,
                    &ctx.all_xids,
                    ctx.session,
                )?;
                // v2.44: EXCLUDE constraints against the same final
                // image.
                crate::exec::indexes::check_exclusion_batch(eng, ctx, dst, &batch, excl)?;
            }
        }
        // v0.8: pairwise unique check — two rows updated to the same unique
        // key in one statement (the index still holds only old entries).
        // v0.9: extended over cascaded updates, grouped by table. v0.70:
        // grouped by destination leaf, including moved rows.
        {
            let mut by_table: HashMap<&str, Vec<(u64, u64, Row)>> = HashMap::new();
            for (dst, id, xmax, nv) in &plan {
                by_table
                    .entry(dst.as_str())
                    .or_default()
                    .push((*id, *xmax, nv.clone()));
            }
            for (_, id, xmax, dst, nv) in &moves {
                by_table
                    .entry(dst.as_str())
                    .or_default()
                    .push((*id, *xmax, nv.clone()));
            }
            for (t, id, xmax, nv) in &cascade.updates {
                // v2.15: a cascade update on a row that is itself a
                // primary target REPLACES the primary image in this
                // check — the pair (primary (123,0), cascade
                // (123,123)) is one row's final image, not two rows
                // colliding on the unique key.
                let rows = by_table.entry(t.as_str()).or_default();
                if let Some(e) = rows.iter_mut().find(|(i, _, _)| i == id) {
                    *e = (*id, *xmax, nv.clone());
                } else {
                    rows.push((*id, *xmax, nv.clone()));
                }
            }
            for (t, p) in &by_table {
                check_update_unique_pairs(eng, t, p, ctx.snap, &ctx.all_xids, ctx.session)?;
            }
        }
        // v2.15: fold cascade updates that target primary rows
        // into the plan itself — applying both would write two
        // live versions of the row (the primary image and the
        // cascade image). The plan entry's final image IS the
        // cascade image; the cascade keeps only non-primary rows.
        {
            let mut rest = Vec::new();
            for (t, id, xmax, nv) in std::mem::take(&mut cascade.updates) {
                if let Some(e) = plan
                    .iter_mut()
                    .find(|(dst, rid, _, _)| *dst == t && *rid == id)
                {
                    e.3 = nv;
                } else {
                    rest.push((t, id, xmax, nv));
                }
            }
            cascade.updates = rest;
        }
        // Apply the cascade after the unique checks pass.
        apply_fk_cascade(eng, ctx, cascade)?;
        let from_schema = from_data.map(|(s, _)| s);
        (
            plan,
            moves,
            ret_new,
            ret_old,
            ret_from,
            ret_prov_ids,
            from_schema,
        )
    };
    // v2.24: a partition move is heap_delete + ExecInsert in PG19
    // (nodeModifyTable.c): the destination leaf's BEFORE INSERT row
    // triggers fire on the routed row, the leaf bound and the row
    // constraints are re-validated on the post-trigger image, and the
    // RLS WITH CHECK below judges that final image — not the
    // SET-clause image (update.sql's trig_d_1_15 pair: SET c=151 must
    // pass once the destination trigger makes it 152, and SET c=150
    // must fail once it becomes 151). Fire the triggers here, before
    // any check or mutation, and fold the final images back into
    // `moves` and their `ret_new` slots (RETURNING also shows the
    // final image in PG). A trigger returning NULL suppresses the
    // insert side of the move; the delete side — and its FK cascade,
    // already applied above — still happens, as in PG.
    let (moves, mut ret_new, mut ret_old, mut ret_from, mut ret_prov_ids) = if moves.is_empty() {
        (moves, ret_new, ret_old, ret_from, ret_prov_ids)
    } else {
        // The ret_new slot of each move, in moves order: ret entries
        // were pushed in encounter order alongside plan rows, and row
        // ids are unique, so the (id, dst) pairs match exactly. If
        // they ever drift, fall back to the pre-v2.24 images rather
        // than misaligning RETURNING.
        let mut slots: Vec<usize> = Vec::with_capacity(moves.len());
        {
            let mut mi = 0;
            for (ri, (rid, rdst)) in ret_prov_ids.iter().enumerate() {
                if mi < moves.len() && moves[mi].1 == *rid && moves[mi].3 == *rdst {
                    slots.push(ri);
                    mi += 1;
                }
            }
        }
        if slots.len() != moves.len() {
            (moves, ret_new, ret_old, ret_from, ret_prov_ids)
        } else {
            let parent_cols: Vec<(String, ColType)> = {
                let t = eng
                    .db
                    .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("target still visible");
                t.columns.clone()
            };
            // Fire per destination leaf, in leaf order for determinism.
            let mut dsts: Vec<String> = moves.iter().map(|m| m.3.clone()).collect();
            dsts.sort_unstable();
            dsts.dedup();
            let mut final_rows: Vec<Option<Row>> = vec![None; moves.len()];
            for dst in &dsts {
                let idxs: Vec<usize> = moves
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| &m.3 == dst)
                    .map(|(i, _)| i)
                    .collect();
                let (leaf_cols, leaf_pinfo) = {
                    let lt = eng
                        .db
                        .find_table(dst, ctx.snap, &ctx.all_xids, ctx.session)
                        .expect("destination leaf still visible");
                    (lt.columns.clone(), lt.partition.clone())
                };
                let rows_only: Vec<Row> = idxs.iter().map(|&i| moves[i].4.clone()).collect();
                let fired = fire_before_insert_triggers(eng, ctx, dst, &leaf_cols, &rows_only)?;
                for (&i, fr) in idxs.iter().zip(fired.iter()) {
                    if let Some(fr) = fr {
                        if fr[..] != moves[i].4[..] {
                            let dst_meta = {
                                let dt = eng
                                    .db
                                    .find_table(dst, ctx.snap, &ctx.all_xids, ctx.session)
                                    .expect("destination leaf still visible");
                                TableMeta::of(dt)
                            };
                            check_row_constraints(
                                eng,
                                ctx.snap,
                                ctx.own,
                                ctx.session,
                                ctx.role,
                                &dst_meta,
                                dst,
                                &fr[..],
                            )?;
                        }
                        if let Some(pinfo) = &leaf_pinfo {
                            check_leaf_bound(eng, ctx, dst, pinfo, &leaf_cols, &fr[..])?;
                        }
                        final_rows[i] = Some(fr.clone());
                    }
                }
            }
            let mut new_moves: Vec<(String, u64, u64, String, Row)> =
                Vec::with_capacity(moves.len());
            let mut ret_new = ret_new;
            let mut drop_slots: Vec<usize> = Vec::new();
            for (i, (m, fin)) in moves.into_iter().zip(final_rows).enumerate() {
                match fin {
                    Some(fr) => {
                        let parent_img = reorder_row(
                            &{
                                let lt = eng
                                    .db
                                    .find_table(&m.3, ctx.snap, &ctx.all_xids, ctx.session)
                                    .expect("destination leaf still visible");
                                lt.columns.clone()
                            },
                            &parent_cols,
                            &fr,
                        );
                        ret_new[slots[i]] = Row::new(parent_img);
                        new_moves.push((m.0, m.1, m.2, m.3, fr));
                    }
                    None => drop_slots.push(slots[i]),
                }
            }
            let mut ret_from = ret_from;
            let mut ret_prov_ids = ret_prov_ids;
            let mut ret_old = ret_old;
            drop_slots.sort_unstable_by(|a, b| b.cmp(a));
            for s in drop_slots {
                ret_new.remove(s);
                ret_old.remove(s);
                ret_from.remove(s);
                ret_prov_ids.remove(s);
            }
            (new_moves, ret_new, ret_old, ret_from, ret_prov_ids)
        }
    };
    // v2.02: replica-identity guard for partitioned targets.
    // v2.05 correction (PG19 ExecInitModifyTable): PG initializes
    // EVERY leaf result relation of a partitioned target (partition
    // pruning uses only the partition key, never the statement's
    // WHERE), so CheckCmdReplicaIdentity fires for all leaves even
    // when no row matches — the publication suite's empty-table
    // UPDATE testpub_tbl8 cases error in PG. The v2.02 touched-only
    // rule let those through. Touched leaves stay in the set for
    // safety (moves can name a non-descendant source).
    {
        let mut check_set: Vec<String> = plan
            .iter()
            .map(|(dst, _, _, _)| dst.clone())
            .chain(moves.iter().map(|(src, _, _, _, _)| src.clone()))
            .collect();
        let is_partitioned = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .and_then(|t| t.partition.as_ref())
            .is_some_and(|p| p.is_partitioned);
        // PG exception: a constant-false WHERE prunes every
        // partition at plan time, so no result relation is ever
        // initialized and the guard does not fire (publication.sql
        // testpub_parted: UPDATE ... WHERE false succeeds despite
        // the missing replica identity).
        let pruned_all = matches!(
            where_,
            Some(crate::sql::Expr::Literal(crate::sql::Literal::Bool(false)))
        );
        if is_partitioned && !pruned_all {
            for (leaf, _) in partition_leaves(eng, ctx, table) {
                check_set.push(leaf);
            }
        }
        let mut seen = HashSet::new();
        for leaf in &check_set {
            if seen.insert(leaf.clone()) {
                check_replica_identity_for(eng, ctx, leaf, true)?;
            }
        }
    }
    // v2.10: BEFORE UPDATE FOR EACH ROW triggers run over the plan
    // before anything is applied (PG19 ExecBRUpdateTriggers): a body
    // returning NULL drops the row from the plan; RETURN NEW (with
    // assignments) substitutes the planned image. Partition-key
    // `moves` are not re-fired (documented hold-back). The hook is
    // skipped wholesale when no leaf has a BEFORE UPDATE trigger.
    // HELD BACK for partitioned parents: PG fires parent BEFORE
    // triggers BEFORE routing, so trigger-modified keys route by
    // their NEW value; rustgres routes UPDATEs by the pre-trigger
    // row, so firing here would corrupt row movement — partitioned
    // parents keep the pre-v2.10 (inert) behavior.
    let plan = {
        let root_is_partitioned = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .map(|t| {
                t.partition
                    .as_ref()
                    .is_some_and(|p| p.is_partitioned && !p.children.is_empty())
            })
            .unwrap_or(false);
        let mut bt_leaves: std::collections::HashSet<String> = std::collections::HashSet::new();
        if !root_is_partitioned {
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for (dst, _, _, _) in &plan {
                if seen.insert(dst.as_str())
                    && leaf_has_before_triggers(eng, ctx, dst, trig_event::UPDATE)
                {
                    bt_leaves.insert(dst.clone());
                }
            }
        }
        if bt_leaves.is_empty() {
            plan
        } else {
            let set_cols: Vec<String> = sets.iter().map(|(c, _)| c.clone()).collect();
            let mut kept = Vec::with_capacity(plan.len());
            for (dst, old_id, prev_xmax, new_values) in plan {
                if !bt_leaves.contains(&dst) {
                    kept.push((dst, old_id, prev_xmax, new_values));
                    continue;
                }
                let (leaf_cols, old_values) = {
                    let t = eng
                        .db
                        .find_table(&dst, ctx.snap, &ctx.all_xids, ctx.session)
                        .expect("leaf still visible; engine lock held throughout");
                    let pos = t
                        .row_pos(old_id)
                        .expect("row version still present; engine lock held throughout");
                    (t.columns.clone(), t.rows[pos].values.clone())
                };
                match fire_before_update_triggers(
                    eng,
                    ctx,
                    &dst,
                    &leaf_cols,
                    &old_values,
                    &new_values[..],
                    &set_cols,
                )? {
                    Some(nv) => kept.push((dst, old_id, prev_xmax, Row::new(nv))),
                    None => {}
                }
            }
            // v2.47: fold the trigger outcome back into the
            // RETURNING images. ret_new was snapshotted from the
            // pre-trigger plan, so a trigger-modified column (the
            // classic `NEW.c = upper(NEW.b)`) rendered stale in
            // RETURNING while the stored row was correct, and a
            // trigger-dropped row kept a RETURNING slot (and an RLS
            // check) it should never have had. Move slots (already
            // folded by the v2.24 block above) are preserved as-is;
            // kept-plan slots take the post-trigger image in parent
            // column order; dropped-plan slots disappear from all
            // three parallel vectors.
            {
                let parent_cols: Vec<(String, ColType)> = eng
                    .db
                    .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("target still visible")
                    .columns
                    .clone();
                let move_keys: std::collections::HashSet<(u64, String)> =
                    moves.iter().map(|m| (m.1, m.3.clone())).collect();
                let mut kept_img: std::collections::HashMap<(u64, String), Row> =
                    std::collections::HashMap::new();
                for (dst, old_id, _, new_values) in &kept {
                    let img = if *dst == table {
                        new_values.clone()
                    } else {
                        let leaf_cols: Vec<(String, ColType)> = eng
                            .db
                            .find_table(dst, ctx.snap, &ctx.all_xids, ctx.session)
                            .map(|t| t.columns.clone())
                            .unwrap_or_else(|| parent_cols.clone());
                        Row::new(reorder_row(&leaf_cols, &parent_cols, new_values))
                    };
                    kept_img.insert((*old_id, dst.clone()), img);
                }
                let mut n_ret: Vec<Row> = Vec::with_capacity(ret_new.len());
                let mut n_old: Vec<Row> = Vec::with_capacity(ret_old.len());
                let mut n_from: Vec<Option<Row>> = Vec::with_capacity(ret_from.len());
                let mut n_prov: Vec<(u64, String)> = Vec::with_capacity(ret_prov_ids.len());
                for (i, (rid, rdst)) in ret_prov_ids.iter().enumerate() {
                    let key = (*rid, rdst.clone());
                    if let Some(img) = kept_img.get(&key) {
                        n_ret.push(img.clone());
                        n_old.push(ret_old[i].clone());
                        n_from.push(ret_from.get(i).cloned().unwrap_or(None));
                        n_prov.push(key);
                    } else if move_keys.contains(&key) {
                        n_ret.push(ret_new[i].clone());
                        n_old.push(ret_old[i].clone());
                        n_from.push(ret_from.get(i).cloned().unwrap_or(None));
                        n_prov.push(key);
                    }
                }
                ret_new = n_ret;
                ret_old = n_old;
                ret_from = n_from;
                ret_prov_ids = n_prov;
            }
            kept
        }
    };
    // v1.95: row-level security WITH CHECK on every updated row's new
    // version (WCO_RLS_UPDATE_CHECK; SELECT policies join as checks
    // when RETURNING is present). ret_new is in target (parent)
    // column order, matching the target schema built here.
    // v2.47: this block now runs AFTER the BEFORE-trigger block
    // above — PG19 judges the post-trigger image (the WCO is
    // evaluated on the tuple the trigger finally produced), and
    // ret_new now holds exactly those images.
    {
        let tdef = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("target still visible")
            .clone();
        if tdef.rls_enabled {
            let schema: Vec<QCol> = tdef
                .columns
                .iter()
                .map(|(n, ty)| QCol {
                    qual: table.to_string(),
                    name: n.clone(),
                    ty: *ty,
                    hidden: false,
                    src_ord: 0,
                })
                .collect();
            for row in &ret_new {
                rls_check_new_row_ctx(
                    eng,
                    ctx,
                    &tdef,
                    table,
                    PolicyCmd::Update,
                    !returning.is_empty(),
                    false,
                    &schema,
                    &row[..],
                )?;
            }
        }
    }
    // Apply: UPDATE = delete old version + insert new version, per leaf.
    // v0.70: moved rows are deleted from their source leaf and inserted
    // into the routed destination leaf.
    // v2.09: (leaf, old, new) images for AFTER UPDATE triggers,
    // collected during the apply loop below.
    let mut after_update_pairs: Vec<(String, Row, Row)> = Vec::new();
    let n = plan.len() + moves.len();
    // v1.40: old -> new version id, for RETURNING system columns.
    let mut new_id_of: Vec<(u64, u64)> = Vec::with_capacity(n);
    {
        let mut by_leaf: std::collections::HashMap<String, Vec<(u64, u64, Row)>> =
            std::collections::HashMap::new();
        for (dst, old_id, prev_xmax, new_values) in plan {
            by_leaf
                .entry(dst)
                .or_default()
                .push((old_id, prev_xmax, new_values));
        }
        // Deterministic leaf order for the WAL log.
        let mut leaves: Vec<String> = by_leaf.keys().cloned().collect();
        leaves.sort_unstable();
        for leaf in &leaves {
            let rows = &by_leaf[leaf.as_str()];
            let mut new_ids = Vec::with_capacity(rows.len());
            for _ in 0..rows.len() {
                new_ids.push(eng.alloc_row_id());
            }
            // The table borrow ends before index maintenance (both need
            // `eng.db` mutably); collect the new versions' keys meanwhile.
            // v1.05: also carry each superseded version's values and toast
            // flags, so toast_update_row can reuse unchanged toast
            // pointers and delete superseded chunks (PG19
            // heap_toast_insert_or_update).
            let mut indexed: Vec<(u64, Row, Row, Vec<u32>)> = Vec::with_capacity(rows.len());
            {
                let t = eng
                    .db
                    .find_table_mut(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("table still visible; engine lock held throughout");
                for ((old_id, prev_xmax, new_values), new_id) in rows.iter().cloned().zip(new_ids) {
                    // v1.40: remember the new version id for RETURNING
                    // system columns.
                    new_id_of.push((old_id, new_id));
                    let pos = t
                        .row_pos(old_id)
                        .expect("row version still present; engine lock held throughout");
                    // v0.13: UpdateRow carries the old values for logical decoding.
                    let old_values = t.rows[pos].values.clone();
                    let old_toast = t.rows[pos].toast.clone();
                    t.rows[pos].xmax = ctx.write_xid;
                    t.push_version(RowVersion::plain(new_id, new_values.clone(), ctx.write_xid));
                    ctx.writes.push(WriteOp::UpdateRow {
                        table: leaf.clone(),
                        old_id,
                        new_id,
                        prev_xmax,
                        old_values: old_values.clone(),
                    });
                    after_update_pairs.push((leaf.clone(), old_values.clone(), new_values.clone()));
                    indexed.push((new_id, new_values, old_values, old_toast));
                }
            }
            // v1.05: TOAST the updated rows with PG19 update semantics —
            // unchanged columns reuse their toast pointers; superseded
            // chunks are deleted transactionally (not left for vacuum).
            for (new_id, new_values, old_values, old_toast) in &indexed {
                toast_update_row(eng, ctx, leaf, *new_id, old_values, old_toast, new_values)?;
            }
            // v0.8: index the new versions (old versions' entries stay; the
            // version chain's xmax makes them invisible).
            for (new_id, new_values, _, _) in &indexed {
                eng.db
                    .index_insert_row(leaf, *new_id, new_values, ctx.session);
            }
        }
    }
    // v0.70: moved rows — delete the old version from the source leaf,
    // insert the new version into the routed destination leaf.
    {
        let mut by_src: std::collections::HashMap<String, Vec<(u64, u64)>> =
            std::collections::HashMap::new();
        let mut by_dst: std::collections::HashMap<String, Vec<(u64, Row)>> =
            std::collections::HashMap::new();
        for (src, old_id, prev_xmax, dst, new_values) in moves {
            let new_id = eng.alloc_row_id();
            // v1.40: remember the new version id for RETURNING system
            // columns.
            new_id_of.push((old_id, new_id));
            by_src.entry(src).or_default().push((old_id, prev_xmax));
            by_dst.entry(dst).or_default().push((new_id, new_values));
        }
        let mut srcs: Vec<String> = by_src.keys().cloned().collect();
        srcs.sort_unstable();
        // v1.05: collect each deleted source version's toast value ids —
        // PG19 models a partition move as heap_delete + heap_insert, so
        // the source version's chunks are deleted eagerly (heap_delete →
        // heap_toast_delete), not left for vacuum.
        let mut doomed_by_src: std::collections::HashMap<String, Vec<u32>> =
            std::collections::HashMap::new();
        for src in &srcs {
            let t = eng
                .db
                .find_table_mut(src, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("source leaf visible; engine lock held throughout");
            for (old_id, prev_xmax) in &by_src[src.as_str()] {
                let pos = t
                    .row_pos(*old_id)
                    .expect("row version still present; engine lock held throughout");
                doomed_by_src
                    .entry(src.clone())
                    .or_default()
                    .extend(t.rows[pos].toast.iter().copied().filter(|v| *v != 0));
                t.rows[pos].xmax = ctx.write_xid;
                ctx.writes.push(WriteOp::DeleteRow {
                    table: src.clone(),
                    row_id: *old_id,
                    prev_xmax: *prev_xmax,
                });
            }
        }
        // v1.05: delete the moved-away versions' chunks transactionally.
        for src in &srcs {
            if let Some(doomed) = doomed_by_src.get(src) {
                if !doomed.is_empty() {
                    toast_delete_chunks(eng, ctx, src, doomed)?;
                }
            }
        }
        let mut dsts: Vec<String> = by_dst.keys().cloned().collect();
        dsts.sort_unstable();
        for dst in &dsts {
            apply_row_inserts(eng, ctx, dst, &by_dst[dst.as_str()])?;
        }
    }
    // v2.09: AFTER UPDATE FOR EACH ROW triggers, per leaf, in plan
    // order. UPDATE OF matching uses the statement's SET list.
    if !after_update_pairs.is_empty() {
        let set_cols: Vec<String> = sets.iter().map(|(c, _)| c.clone()).collect();
        let mut by_leaf: std::collections::HashMap<String, Vec<(Option<Row>, Option<Row>)>> =
            std::collections::HashMap::new();
        let mut leaf_order: Vec<String> = Vec::new();
        for (leaf, o, n) in after_update_pairs {
            if !by_leaf.contains_key(&leaf) {
                leaf_order.push(leaf.clone());
            }
            by_leaf.entry(leaf).or_default().push((Some(o), Some(n)));
        }
        for leaf in leaf_order {
            let leaf_cols: Vec<(String, ColType)> = {
                let t = eng
                    .db
                    .find_table(&leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("leaf still visible");
                t.columns.clone()
            };
            let pairs = by_leaf.remove(&leaf).unwrap_or_default();
            fire_after_row_triggers(
                eng,
                ctx,
                &leaf,
                &leaf_cols,
                trig_event::UPDATE,
                &pairs,
                Some(&set_cols),
            )?;
        }
    }
    // v0.10: RETURNING evaluates against the NEW row values. v0.70:
    // `ret_new` holds them in parent column order (leaves may reorder).
    let (ret_cols, ret_out): (Vec<(String, ColType)>, Vec<Row>) = if returning.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        // v0.76: UPDATE ... FROM — RETURNING may reference the FROM tables
        // (PG19); describe against the FROM schemas plus the target (with
        // the alias as the visible qualifier), mirroring the runtime's
        // combined evaluation schema below.
        let rqual = alias.as_deref().unwrap_or(table);
        let extra: Vec<Vec<QCol>> = from_schema
            .as_ref()
            .map(|s| vec![s.clone()])
            .unwrap_or_default();
        let (cols, returning_expanded) = describe_returning(
            eng,
            ctx.snap,
            ctx.own,
            ctx.session,
            table,
            rqual,
            &extra,
            returning,
            true,
        )?;
        let schema: Vec<QCol> = {
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("table still visible; engine lock held throughout");
            t.columns
                .iter()
                .map(|(n, ty)| QCol {
                    qual: rqual.to_string(),
                    name: n.clone(),
                    ty: *ty,

                    hidden: false,
                    src_ord: 0,
                })
                .collect()
        };
        // v1.40: per-row provenance for RETURNING system columns —
        // the new version's (destination leaf, new row id). PG evaluates
        // UPDATE ... RETURNING against the new row version.
        let new_id_of: std::collections::HashMap<u64, u64> = new_id_of.into_iter().collect();
        let ret_prov: Vec<RowProv> = ret_prov_ids
            .iter()
            .map(|(old_id, dst)| RowProv {
                qual: rqual.to_string(),
                table: dst.clone(),
                // Defensive: every planned row is applied, so the id is
                // always present; u64::MAX keeps system columns a clean
                // 42703 if that ever drifts.
                row_id: new_id_of.get(old_id).copied().unwrap_or(u64::MAX),
            })
            .collect();
        // v1.40: the FROM range's qualifier, for the ambiguity check on
        // unqualified system-column references (its row ids are not
        // tracked, so its system columns stay 42703).
        let from_qual: Option<String> = from_schema
            .as_ref()
            .and_then(|fs| fs.first().map(|c| c.qual.clone()));
        // v2.56: RETURNING old/new frames (PG19) — present only
        // when the expanded list references them. They precede the
        // target frame: unqualified refs resolve to the LAST frame
        // (the target), qualified old./new. refs find their frame.
        let uses_old_new = returning_expanded.iter().any(|it| {
            let SelectItem::Expr { expr, .. } = it else {
                return false;
            };
            let mut refs = Vec::new();
            crate::sql::collect_col_refs(expr, &mut refs);
            refs.iter()
                .any(|(q, _)| q.as_deref() == Some("old") || q.as_deref() == Some("new"))
        });
        let old_schema: Vec<QCol> = schema
            .iter()
            .map(|c| QCol {
                qual: "old".to_string(),
                ..c.clone()
            })
            .collect();
        let new_schema: Vec<QCol> = schema
            .iter()
            .map(|c| QCol {
                qual: "new".to_string(),
                ..c.clone()
            })
            .collect();
        // v2.56: RETURNING images must carry computed VIRTUAL
        // generated values — the stored cells are write-time
        // placeholders, stale after an UPDATE changes a source
        // column (PG computes them for the RETURNING image;
        // evaluation errors propagate). Applies to the plain
        // target image too, not only old/new.
        {
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("table still visible; engine lock held throughout");
            if t.gen_cols.iter().any(|g| g.is_some()) {
                let meta = TableMeta::of(t);
                for row in ret_new.iter_mut().chain(ret_old.iter_mut()) {
                    let mut cells = std::mem::take(row).into_cells();
                    if cells.len() == meta.columns.len() {
                        compute_generated_columns_strict(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            &meta,
                            &mut cells,
                        )?;
                    }
                    *row = Row::new(cells);
                }
            }
        }
        let mut out_rows = Vec::with_capacity(ret_new.len());
        for (((new_values, old_values), frow_opt), rp) in ret_new
            .iter()
            .zip(ret_old.iter())
            .zip(ret_from.iter())
            .zip(ret_prov.iter())
        {
            // v0.76: UPDATE ... FROM — RETURNING sees the FROM columns too.
            // Combine into a single schema (FROM first, then target) so
            // unqualified refs resolve.
            let (cschema, cvalues): (Vec<QCol>, Vec<Value>) = match (from_schema.as_ref(), frow_opt)
            {
                (Some(fs), Some(fv)) => {
                    let mut cs = fs.clone();
                    cs.extend(schema.iter().cloned());
                    let mut cv = fv.clone().into_cells();
                    cv.extend(new_values.iter().cloned());
                    (cs, cv)
                }
                _ => (schema.clone(), new_values.to_vec()),
            };
            let mut scopes: Vec<(&[QCol], &[Value])> = Vec::new();
            if uses_old_new {
                scopes.push((&old_schema, old_values));
                scopes.push((&new_schema, new_values));
            }
            scopes.push((&cschema, &cvalues));
            // v1.40: provenance for the scope's ranges — the FROM range
            // (if any) first, then the target. The FROM entry is a
            // sentinel: only its qualifier participates.
            let prov: Vec<RowProv> = match (&from_qual, frow_opt) {
                (Some(fq), Some(_)) => vec![
                    RowProv {
                        qual: fq.clone(),
                        table: String::new(),
                        row_id: u64::MAX,
                    },
                    rp.clone(),
                ],
                _ => vec![rp.clone()],
            };
            out_rows.push(Row::new(project_returning(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                &scopes,
                prov.as_slice(),
                &returning_expanded,
                &ctes,
                Some(qwrite_from_ctx(
                    &mut *ctx.writes,
                    ctx.write_xid,
                    ctx.level,
                    ctx.default_toast_compression,
                )),
            )?));
        }
        (cols, out_rows)
    };
    Ok(ExecResult::Dml {
        tag: format!("UPDATE {}", n),
        columns: ret_cols,
        rows: ret_out,
    })
}

/// v2.19: DELETE entry point — rules first (exec/rules.rs).
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_delete(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    alias: &Option<String>,
    using: &[FromItem],
    where_: &Option<Expr>,
    with: &[CteDef],
    returning: &[SelectItem],
    // v2.43: DELETE FROM ONLY — false expands over inheritance children.
    only: bool,
) -> Result<ExecResult, ExecError> {
    let out = match crate::exec::rules::try_fire_delete(
        eng, ctx, table, alias, using, where_, with, returning, only,
    ) {
        Some(r) => r,
        None => exec_delete_inner(eng, ctx, table, alias, using, where_, with, returning, only),
    };
    if let Ok(res) = &out {
        let n = pgstat_dml_count(res);
        if n > 0 {
            if let Some(key) = pgstat_count_key(eng, ctx, table) {
                record_delete(eng, ctx.session, ctx.own, &key, n);
            }
        }
    }
    out
}

pub(crate) fn exec_delete_inner(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    table: &str,
    alias: &Option<String>,
    using: &[FromItem],
    where_: &Option<Expr>,
    with: &[CteDef],
    returning: &[SelectItem],
    only: bool,
) -> Result<ExecResult, ExecError> {
    // v2.36: DML on a foreign table reaches the wrapper (55000
    // for the handler-less wrappers modeled here).
    if let Some(e) = foreign_scan_error(&eng.db, table) {
        return Err(e);
    }
    // v2.65: restrict_nonsystem_relation_kind applies to every
    // view target (INSTEAD-trigger and auto-updatable alike).
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && eng.db.find_view(table, ctx.snap, ctx.own).is_some()
    {
        crate::exec::views::check_view_access_restricted(table)?;
    }
    // v2.14: DELETE on a view with INSTEAD OF triggers.
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && !instead_triggers_for(eng, ctx, table, trig_event::DELETE).is_empty()
    {
        return exec_delete_view(eng, ctx, table, using, where_, returning);
    }
    // v2.18: DELETE on an auto-updatable view.
    if eng
        .db
        .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
        .is_none()
        && is_plain_view(eng, ctx, table)
    {
        return exec_delete_auto_view(eng, ctx, table, alias, using, where_, with, returning);
    }
    // v0.11: DELETE needs DELETE privilege on the table.
    require_table_priv(eng, ctx, table, crate::storage::PRIV_DELETE, "DELETE")?;
    // v2.02: replica-identity guard (see exec_update; partitioned
    // targets check their touched leaves after planning).
    check_replica_identity_for(eng, ctx, table, false)?;
    // v2.47: WHERE CURRENT OF (see exec_update_inner).
    let current_of: Option<(String, u32)> = match where_ {
        Some(Expr::CurrentOf(name)) => Some(current_of_row().ok_or_else(|| {
            exec_err(
                "0A000",
                format!(
                    "WHERE CURRENT OF cursor \"{}\" is not supported in this context",
                    name
                ),
            )
        })?),
        _ => None,
    };
    // v1.96: columns READ by the WHERE clause need SELECT.
    if let Some(w) = where_ {
        check_dml_read_cols(eng, ctx, table, alias.as_deref(), &[w], &[])?;
    }
    // v0.65: an alias makes it the visible qualifier in WHERE/RETURNING
    // (PG's alias clause); storage and privileges use the real name.
    let qual = alias.as_deref().unwrap_or(table);
    // v0.10: WITH materialization (validated; plain DELETE cannot reference
    // the CTEs, but the RETURNING list can via subqueries).
    let ctes = materialize_dml_ctes(eng, &mut *ctx, with)?;
    // Plan first for statement atomicity (WHERE type errors must not
    // leave half the rows deleted). v0.70: a partitioned target scans
    // every leaf; the plan records (leaf, id, xmax, values in parent
    // order for RETURNING, values in leaf order for FK cascades, toast).
    let (plan, ret_using, using_schema): (
        Vec<(String, u64, u64, Row, Row, Vec<u32>)>,
        Vec<Option<Row>>,
        Option<Vec<QCol>>,
    ) = {
        let t = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", table)))?;
        let meta = TableMeta::of(t);
        let partitioned = t.partition.is_some();
        let columns = meta.columns.clone();
        // v0.22: the WHERE clause is a full predicate expression
        // (like SELECT's). The schema carries the target table name
        // as qualifier so `tbl.col` references resolve, as in
        // PostgreSQL's DELETE. Visible rows are copied out first so the
        // borrow of `t` ends before predicate evaluation, which needs
        // `&mut eng` (subqueries).
        let schema: Vec<QCol> = meta
            .columns
            .iter()
            .map(|(n, ty)| QCol {
                qual: qual.to_string(),
                name: n.clone(),
                ty: *ty,

                hidden: false,
                src_ord: 0,
            })
            .collect();
        let mut current_of_id: Option<u64> = None;
        let vis: Vec<(String, u64, u64, Row, Row, Vec<u32>)> = {
            // (leaf, id, xmax, values parent order, values leaf order, toast)
            let mut v = Vec::new();
            // v0.70: partitioned targets scan every leaf, remapping rows
            // to the parent's column order for WHERE evaluation.
            let targets: Vec<(String, Vec<(String, ColType)>)> = if partitioned {
                let mut ls = partition_leaves(eng, ctx, table);
                if ls.is_empty() {
                    ls.push((table.to_string(), columns.clone()));
                }
                ls
            } else if only {
                vec![(table.to_string(), columns.clone())]
            } else {
                // v2.43: plain inheritance expansion (PG19).
                inheritance_targets(eng, ctx, table)
            };
            // v2.47: resolve WHERE CURRENT OF to the live row id.
            if let Some((cap_table, pos)) = &current_of {
                if targets.iter().any(|(leaf, _)| same_rel(leaf, cap_table)) {
                    current_of_id = resolve_current_of_id(eng, ctx, cap_table, *pos);
                }
            }
            for (leaf, leaf_cols) in &targets {
                let lt = eng
                    .db
                    .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("leaf still visible; engine lock held throughout");
                for r in lt
                    .rows
                    .iter()
                    .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
                {
                    let pv = if *leaf == table {
                        r.values.clone()
                    } else {
                        Row::new(reorder_row(leaf_cols, &columns, &r.values))
                    };
                    v.push((
                        leaf.clone(),
                        r.id,
                        r.xmax,
                        pv,
                        r.values.clone(),
                        r.toast.clone(),
                    ));
                }
            }
            v
        };
        // v1.95: row-level security — the target's DELETE USING group
        // (plus the SELECT group when a WHERE clause or RETURNING
        // requires SELECT perms) filters candidate rows; invisible
        // rows are simply not deleted.
        let vis: Vec<(String, u64, u64, Row, Row, Vec<u32>)> = {
            let tdef = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("target still visible")
                .clone();
            if !tdef.rls_enabled {
                vis
            } else {
                let mut cmds = vec![PolicyCmd::Delete];
                if where_.is_some() || !returning.is_empty() {
                    cmds.push(PolicyCmd::Select);
                }
                let mut lock_ids = Vec::new();
                let mut q = Q {
                    eng: &mut *eng,
                    snap: ctx.snap,
                    own: ctx.own,
                    all_xids: ctx.all_xids.clone(),
                    session: ctx.session,
                    role: ctx.role,
                    read_only: ctx.read_only,
                    depth: 0,
                    lock_ids: &mut lock_ids,
                    ctes: ctes.clone(),
                    wctx: None,
                    srf_vals: Vec::new(),
                    grouping_union: None,
                    grouping_frame: Vec::new(),
                    priv_scopes: Vec::new(),
                    priv_role_override: None,
                    hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                    immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                    plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                    hashed_in: Rc::new(RefCell::new(Vec::new())),
                    pending_updates: None,
                    write: Some(qwrite_from_ctx(
                        &mut *ctx.writes,
                        ctx.write_xid,
                        ctx.level,
                        ctx.default_toast_compression,
                    )),
                };
                match rls_visibility_groups(&mut q, &tdef, table, &cmds)? {
                    None => vis,
                    Some(groups) => {
                        let mut kept = Vec::with_capacity(vis.len());
                        for entry in vis {
                            // v2.47: provenance for system-column quals.
                            let prov = RowProv {
                                qual: schema
                                    .first()
                                    .map(|c| c.qual.clone())
                                    .unwrap_or_else(|| table.to_string()),
                                table: entry.0.clone(),
                                row_id: entry.1,
                            };
                            if rls_row_visible(
                                &mut q,
                                table,
                                &schema,
                                &entry.3,
                                &groups,
                                Some(prov),
                            )? {
                                kept.push(entry);
                            }
                        }
                        kept
                    }
                }
            }
        };
        let mut plan = Vec::new();
        // v0.76: the USING row matched for each deleted target row,
        // parallel to `plan` (None without USING) — RETURNING may
        // reference USING columns (PG19).
        let mut plan_using: Vec<Option<Row>> = Vec::new();
        // v0.74: DELETE ... USING — evaluate the USING from-items once
        // (like SELECT's FROM); each target row is tested against the
        // cross product, and deleted if any combination satisfies WHERE.
        let using_data: Option<(Vec<QCol>, Vec<QRow>)> = if using.is_empty() {
            None
        } else {
            let mut lock_ids = Vec::new();
            let mut q = Q {
                eng: &mut *eng,
                snap: ctx.snap,
                own: ctx.own,
                all_xids: ctx.all_xids.clone(),
                session: ctx.session,
                role: ctx.role,
                read_only: ctx.read_only,
                depth: 0,
                lock_ids: &mut lock_ids,
                ctes: ctes.clone(),
                wctx: None,
                srf_vals: Vec::new(),
                grouping_union: None,
                grouping_frame: Vec::new(),
                priv_scopes: Vec::new(),
                priv_role_override: None,
                hashed_exists: Rc::new(RefCell::new(HashMap::new())),
                immutable_fn_cache: Rc::new(RefCell::new(HashMap::new())),
                plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
                hashed_in: Rc::new(RefCell::new(Vec::new())),
                pending_updates: None,
                write: Some(qwrite_from_ctx(
                    &mut *ctx.writes,
                    ctx.write_xid,
                    ctx.level,
                    ctx.default_toast_compression,
                )),
            };
            let (uschema, urows) =
                build_from(&mut q, &[], using, None, false, false, false, None, None)?;
            Some((uschema, urows))
        };
        for (leaf, id, xmax, values, leaf_values, _toast) in &vis {
            check_write_conflict(eng, *xmax, ctx.level)?;
            let (row_matches, using_row): (bool, Option<Row>) = match where_ {
                // v0.76: without WHERE every target row is deleted (v0.74
                // behavior) — but only when USING produced at least one
                // row (PG19 cross-product semantics); RETURNING sees the
                // first USING row, if any.
                None => match using_data.as_ref() {
                    Some((_, urows)) if urows.is_empty() => (false, None),
                    Some((_, urows)) => (true, urows.first().map(|u| u.cells.clone())),
                    None => (true, None),
                },
                // v2.47: WHERE CURRENT OF matches exactly the
                // cursor's row.
                Some(Expr::CurrentOf(_)) => (current_of_id == Some(*id), None),
                Some(pred) => {
                    if let Some((uschema, urows)) = &using_data {
                        // Target frame last: unqualified refs resolve to
                        // the target table (eval_dml_expr convention).
                        let mut matched = false;
                        let mut matched_urow: Option<Row> = None;
                        for urow in urows {
                            let v = eval_dml_expr(
                                eng,
                                ctx.snap,
                                ctx.own,
                                ctx.session,
                                ctx.role,
                                &[(uschema, &urow.cells), (&schema, values)],
                                None,
                                pred,
                                &ctes,
                                None,
                                Some(qwrite_from_ctx(
                                    &mut *ctx.writes,
                                    ctx.write_xid,
                                    ctx.level,
                                    ctx.default_toast_compression,
                                )),
                            )?;
                            if v == Value::Bool(true) {
                                matched = true;
                                // v0.76: remember the USING row for
                                // RETURNING (first match wins here; PG
                                // picks an arbitrary match).
                                matched_urow = Some(urow.cells.clone());
                                break;
                            }
                        }
                        (matched, matched_urow)
                    } else {
                        let v = eval_update_expr(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            &schema,
                            values,
                            pred,
                            &ctes,
                            None,
                            Some(qwrite_from_ctx(
                                &mut *ctx.writes,
                                ctx.write_xid,
                                ctx.level,
                                ctx.default_toast_compression,
                            )),
                        )?;
                        (v == Value::Bool(true), None)
                    }
                }
            };
            if row_matches {
                // Only rows we actually delete conflict with FOR UPDATE
                // locks — merely scanning a locked row is fine.
                check_row_lock(eng, leaf, *id, ctx.own)?;
                plan.push((
                    leaf.clone(),
                    *id,
                    *xmax,
                    values.clone(),
                    leaf_values.clone(),
                    _toast.clone(),
                ));
                // v0.76: parallel USING row for RETURNING.
                plan_using.push(using_row);
            }
        }
        // v2.10: BEFORE DELETE FOR EACH ROW triggers (PG19
        // ExecBRDeleteTriggers): a body returning NULL keeps the row
        // (it leaves the plan, so FK cascades and RETURNING skip it
        // too). Skipped wholesale when no leaf has such a trigger.
        // The leaf scan is per DISTINCT leaf (an 80k-row plan must
        // not rescan the catalog per row). Held back for partitioned
        // parents, like BEFORE UPDATE (PG fires parent BEFORE
        // triggers before routing; see the UPDATE hook note).
        {
            let root_is_partitioned = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .map(|t| {
                    t.partition
                        .as_ref()
                        .is_some_and(|p| p.is_partitioned && !p.children.is_empty())
                })
                .unwrap_or(false);
            let mut bt_leaves: std::collections::HashSet<String> = std::collections::HashSet::new();
            if !root_is_partitioned {
                let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
                for (leaf, _, _, _, _, _) in &plan {
                    if seen.insert(leaf.as_str())
                        && leaf_has_before_triggers(eng, ctx, leaf, trig_event::DELETE)
                    {
                        bt_leaves.insert(leaf.clone());
                    }
                }
            }
            if !bt_leaves.is_empty() {
                let mut kept_plan = Vec::with_capacity(plan.len());
                let mut kept_using = Vec::with_capacity(plan_using.len());
                for (entry, using_row) in plan.into_iter().zip(plan_using.into_iter()) {
                    let (leaf, _, _, _, leaf_values, _) = &entry;
                    if !bt_leaves.contains(leaf.as_str()) {
                        kept_plan.push(entry);
                        kept_using.push(using_row);
                        continue;
                    }
                    let leaf_cols: Vec<(String, ColType)> = {
                        let t = eng
                            .db
                            .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                            .expect("leaf still visible; engine lock held throughout");
                        t.columns.clone()
                    };
                    if fire_before_delete_triggers(eng, ctx, leaf, &leaf_cols, &leaf_values[..])? {
                        kept_plan.push(entry);
                        kept_using.push(using_row);
                    }
                }
                plan = kept_plan;
                plan_using = kept_using;
            }
        }
        // v0.9: parent-side FK actions for the deleted rows, grouped by
        // the leaf holding each row (v0.70).
        let mut cascade = FkCascade::default();
        // v2.15: the statement's own targets are already dead for RI
        // purposes (a self-referencing row deleted together with its
        // parent must not block the delete).
        cascade.stmt_deletes = plan
            .iter()
            .map(|(leaf, id, _, _, _, _)| (leaf.clone(), *id))
            .collect();
        {
            let mut by_leaf: std::collections::HashMap<&str, Vec<(u64, Row, Option<Row>)>> =
                std::collections::HashMap::new();
            for (leaf, id, _, _, leaf_values, _) in &plan {
                by_leaf
                    .entry(leaf.as_str())
                    .or_default()
                    .push((*id, leaf_values.clone(), None));
            }
            for (leaf, changed) in &by_leaf {
                let leaf_meta = {
                    let lt = eng
                        .db
                        .find_table(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                        .expect("leaf visible; engine lock held throughout");
                    TableMeta::of(lt)
                };
                plan_fk_cascade(
                    eng,
                    ctx.snap,
                    ctx.own,
                    ctx.session,
                    ctx.role,
                    ctx.level,
                    leaf,
                    &leaf_meta,
                    changed,
                    0,
                    &mut cascade,
                    &[],
                )?;
            }
        }
        apply_fk_cascade(eng, ctx, cascade)?;
        // v0.76: USING schema for RETURNING (None without USING).
        let using_schema = using_data.map(|(s, _)| s);
        (plan, plan_using, using_schema)
    };
    // v2.02: replica-identity guard for partitioned targets.
    // v2.05: all leaves, as in exec_update (PG init-time check).
    {
        let mut check_set: Vec<String> = plan
            .iter()
            .map(|(leaf, _, _, _, _, _)| leaf.clone())
            .collect();
        let is_partitioned = eng
            .db
            .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
            .and_then(|t| t.partition.as_ref())
            .is_some_and(|p| p.is_partitioned);
        let pruned_all = matches!(
            where_,
            Some(crate::sql::Expr::Literal(crate::sql::Literal::Bool(false)))
        );
        if is_partitioned && !pruned_all {
            for (leaf, _) in partition_leaves(eng, ctx, table) {
                check_set.push(leaf);
            }
        }
        let mut seen = HashSet::new();
        for leaf in &check_set {
            if seen.insert(leaf.clone()) {
                check_replica_identity_for(eng, ctx, leaf, false)?;
            }
        }
    }
    let n = plan.len();
    // v0.10: DELETE RETURNING evaluates against the OLD row values —
    // collect them before the plan is consumed by the apply loop.
    let ret_vals: Vec<Row> = plan.iter().map(|(_, _, _, v, _, _)| v.clone()).collect();
    // v0.39: the deleted versions' toast value ids, for chunk cleanup below.
    let mut vids_by_leaf: std::collections::HashMap<String, Vec<u32>> =
        std::collections::HashMap::new();
    for (leaf, _, _, _, _, toast) in &plan {
        vids_by_leaf
            .entry(leaf.clone())
            .or_default()
            .extend(toast.iter().copied().filter(|v| *v != 0));
    }
    // v0.70: apply per leaf.
    {
        let mut by_leaf: std::collections::HashMap<&str, Vec<(u64, u64)>> =
            std::collections::HashMap::new();
        for (leaf, id, prev_xmax, _, _, _) in &plan {
            by_leaf
                .entry(leaf.as_str())
                .or_default()
                .push((*id, *prev_xmax));
        }
        let mut leaves: Vec<&str> = by_leaf.keys().copied().collect();
        leaves.sort_unstable();
        for leaf in leaves {
            let t = eng
                .db
                .find_table_mut(leaf, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("table still visible; engine lock held throughout");
            for (id, prev_xmax) in &by_leaf[leaf] {
                let pos = t
                    .row_pos(*id)
                    .expect("row version still present; engine lock held throughout");
                t.rows[pos].xmax = ctx.write_xid;
                ctx.writes.push(WriteOp::DeleteRow {
                    table: leaf.to_string(),
                    row_id: *id,
                    prev_xmax: *prev_xmax,
                });
            }
        }
    }
    // v0.39: deleting a row version deletes its out-of-line toast chunks
    // too (PG19 heap_delete calls heap_toast_delete immediately). Staged
    // as WriteOps so the chunk deletions are transactional and WAL-logged;
    // ROLLBACK restores them via the DeleteRow undo. v0.70: per leaf.
    {
        let mut leaves: Vec<String> = vids_by_leaf.keys().cloned().collect();
        leaves.sort_unstable();
        for leaf in &leaves {
            toast_delete_chunks(eng, ctx, leaf, &vids_by_leaf[leaf.as_str()])?;
        }
    }
    // v2.09: AFTER DELETE FOR EACH ROW triggers, per leaf (the
    // plan's leaf-order images), in plan order.
    {
        let mut by_leaf: std::collections::HashMap<String, Vec<(Option<Row>, Option<Row>)>> =
            std::collections::HashMap::new();
        let mut leaf_order: Vec<String> = Vec::new();
        for (leaf, _, _, _, leaf_values, _) in &plan {
            if !by_leaf.contains_key(leaf) {
                leaf_order.push(leaf.clone());
            }
            by_leaf
                .entry(leaf.clone())
                .or_default()
                .push((Some(leaf_values.clone()), None));
        }
        for leaf in leaf_order {
            let leaf_cols: Vec<(String, ColType)> = {
                let t = eng
                    .db
                    .find_table(&leaf, ctx.snap, &ctx.all_xids, ctx.session)
                    .expect("leaf still visible");
                t.columns.clone()
            };
            let pairs = by_leaf.remove(&leaf).unwrap_or_default();
            fire_after_row_triggers(
                eng,
                ctx,
                &leaf,
                &leaf_cols,
                trig_event::DELETE,
                &pairs,
                None,
            )?;
        }
    }
    // v0.10: RETURNING.
    let (ret_cols, ret_out): (Vec<(String, ColType)>, Vec<Row>) = if returning.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        // v0.76: DELETE ... USING — RETURNING may reference the USING
        // tables (PG19); describe against the USING schemas plus the
        // target, mirroring the runtime's combined evaluation schema.
        let extra: Vec<Vec<QCol>> = using_schema
            .as_ref()
            .map(|s| vec![s.clone()])
            .unwrap_or_default();
        let (cols, returning_expanded) = describe_returning(
            eng,
            ctx.snap,
            ctx.own,
            ctx.session,
            table,
            qual,
            &extra,
            returning,
            true,
        )?;
        let schema: Vec<QCol> = {
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("table still visible; engine lock held throughout");
            t.columns
                .iter()
                .map(|(n, ty)| QCol {
                    qual: qual.to_string(),
                    name: n.clone(),
                    ty: *ty,

                    hidden: false,
                    src_ord: 0,
                })
                .collect()
        };
        // v1.40: per-row provenance for RETURNING system columns —
        // the deleted version's (leaf, old row id). PG evaluates
        // DELETE ... RETURNING against the old row version (its xmax is
        // the deleting xid). ret_vals is parallel to plan.
        let ret_prov: Vec<RowProv> = plan
            .iter()
            .map(|(leaf, id, _, _, _, _)| RowProv {
                qual: qual.to_string(),
                table: leaf.clone(),
                row_id: *id,
            })
            .collect();
        // v1.40: the USING range's qualifier, for the ambiguity check
        // on unqualified system-column references (its row ids are not
        // tracked, so its system columns stay 42703).
        let using_qual: Option<String> = using_schema
            .as_ref()
            .and_then(|us| us.first().map(|c| c.qual.clone()));
        // v2.56: RETURNING images must carry computed VIRTUAL
        // generated values (the deleted rows' stored cells are
        // write-time placeholders, possibly stale after UPDATEs).
        let mut ret_vals = ret_vals;
        {
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("table still visible; engine lock held throughout");
            if t.gen_cols.iter().any(|g| g.is_some()) {
                let meta = TableMeta::of(t);
                for row in ret_vals.iter_mut() {
                    let mut cells = std::mem::take(row).into_cells();
                    if cells.len() == meta.columns.len() {
                        compute_generated_columns_strict(
                            eng,
                            ctx.snap,
                            ctx.own,
                            ctx.session,
                            ctx.role,
                            &meta,
                            &mut cells,
                        )?;
                    }
                    *row = Row::new(cells);
                }
            }
        }
        // v2.56: RETURNING old/new frames (PG19) — old is the
        // deleted row, new is all-NULL. Present only when the
        // expanded list references them; they precede the target
        // frame so unqualified refs still resolve to the target.
        let uses_old_new = returning_expanded.iter().any(|it| {
            let SelectItem::Expr { expr, .. } = it else {
                return false;
            };
            let mut refs = Vec::new();
            crate::sql::collect_col_refs(expr, &mut refs);
            refs.iter()
                .any(|(q, _)| q.as_deref() == Some("old") || q.as_deref() == Some("new"))
        });
        let old_schema: Vec<QCol> = schema
            .iter()
            .map(|c| QCol {
                qual: "old".to_string(),
                ..c.clone()
            })
            .collect();
        let new_schema: Vec<QCol> = schema
            .iter()
            .map(|c| QCol {
                qual: "new".to_string(),
                ..c.clone()
            })
            .collect();
        let mut out_rows = Vec::with_capacity(ret_vals.len());
        for ((values, urow_opt), rp) in ret_vals.iter().zip(ret_using.iter()).zip(ret_prov.iter()) {
            // v0.76: DELETE ... USING — RETURNING sees the USING columns
            // too. Combine into a single schema (USING first, then
            // target), mirroring UPDATE ... FROM.
            let (cschema, cvalues): (Vec<QCol>, Vec<Value>) =
                match (using_schema.as_ref(), urow_opt) {
                    (Some(us), Some(uv)) => {
                        let mut cs = us.clone();
                        cs.extend(schema.iter().cloned());
                        let mut cv = uv.clone().into_cells();
                        cv.extend(values.iter().cloned());
                        (cs, cv)
                    }
                    _ => (schema.clone(), values.to_vec()),
                };
            let null_row: Vec<Value> = vec![Value::Null; values.len()];
            let mut scopes: Vec<(&[QCol], &[Value])> = Vec::new();
            if uses_old_new {
                scopes.push((&old_schema, values));
                scopes.push((&new_schema, &null_row));
            }
            scopes.push((&cschema, &cvalues));
            // v1.40: provenance for the scope's ranges — the USING range
            // (if any) first, then the target. The USING entry is a
            // sentinel: only its qualifier participates.
            let prov: Vec<RowProv> = match (&using_qual, urow_opt) {
                (Some(uq), Some(_)) => vec![
                    RowProv {
                        qual: uq.clone(),
                        table: String::new(),
                        row_id: u64::MAX,
                    },
                    rp.clone(),
                ],
                _ => vec![rp.clone()],
            };
            out_rows.push(Row::new(project_returning(
                eng,
                ctx.snap,
                ctx.own,
                ctx.session,
                ctx.role,
                &scopes,
                prov.as_slice(),
                &returning_expanded,
                &ctes,
                Some(qwrite_from_ctx(
                    &mut *ctx.writes,
                    ctx.write_xid,
                    ctx.level,
                    ctx.default_toast_compression,
                )),
            )?));
        }
        (cols, out_rows)
    };
    Ok(ExecResult::Dml {
        tag: format!("DELETE {}", n),
        columns: ret_cols,
        rows: ret_out,
    })
}

// --- v0.16: TRUNCATE ---------------------------------------------------------
pub(crate) fn exec_truncate(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    tables: &[String],
    restart_identity: bool,
    cascade: bool,
) -> Result<ExecResult, ExecError> {
    if restart_identity {
        // Sequence ownership is not tracked by the engine yet; refusing
        // is more honest than silently not resetting.
        return Err(exec_err(
            "0A000",
            "TRUNCATE ... RESTART IDENTITY is not supported yet",
        ));
    }
    // v2.07: the covered set of a named table — itself, its partition
    // ancestors, and its whole partition subtree. PG's TRUNCATE treats
    // the partition tree as one object for FK purposes (truncate.c):
    // an FK referencing the partitioned ROOT pulls its table in when
    // a LEAF is named with CASCADE, and blocks a leaf truncate
    // without CASCADE.
    let covered_of = |eng: &Engine, ctx: &StmtCtx, t: &str| -> Vec<String> {
        let mut out = vec![t.to_string()];
        let mut cur = t.to_string();
        loop {
            let parent = eng
                .db
                .find_table(&cur, ctx.snap, &ctx.all_xids, ctx.session)
                .and_then(|tt| tt.partition.as_ref().and_then(|p| p.parent.clone()));
            match parent {
                Some(p) => {
                    if !out.contains(&p) {
                        out.push(p.clone());
                    }
                    cur = p;
                }
                None => break,
            }
        }
        let mut stack = vec![t.to_string()];
        while let Some(n) = stack.pop() {
            if let Some(tt) = eng.db.find_table(&n, ctx.snap, &ctx.all_xids, ctx.session) {
                if let Some(p) = &tt.partition {
                    for c in &p.children {
                        if !out.contains(c) {
                            out.push(c.clone());
                        }
                        stack.push(c.clone());
                    }
                }
            }
        }
        out
    };
    // Resolve the table closure first (statement atomicity: a missing
    // table or FK violation fails before anything is removed).
    let mut targets: Vec<String> = tables.to_vec();
    if cascade {
        // Like Postgres, CASCADE pulls in every table holding a foreign
        // key that references a truncated table (transitively) — where
        // "references a truncated table" means references any table in
        // its covered set (v2.07: incl. the partitioned root of a
        // named leaf). Pulled tables are truncated IN FULL.
        let mut i = 0;
        while i < targets.len() {
            let t = targets[i].clone();
            for refd in covered_of(eng, ctx, &t) {
                for (child, _) in fks_referencing(eng, ctx.snap, ctx.own, ctx.session, &refd) {
                    if !targets.contains(&child) {
                        targets.push(child);
                    }
                }
            }
            i += 1;
        }
    } else {
        // v2.07: FK references from tables that are themselves in the
        // statement's set do not block (PG's statement-set rule, the
        // same one DROP TABLE learned in v2.05); references via any
        // covered table (incl. partition ancestors) do.
        let named_covered: Vec<String> = tables
            .iter()
            .flat_map(|t| covered_of(eng, ctx, t))
            .collect();
        for t in tables {
            for refd in covered_of(eng, ctx, t) {
                let refs = fks_referencing(eng, ctx.snap, ctx.own, ctx.session, &refd);
                let blocker = refs.iter().find(|(child, _)| {
                    !named_covered.contains(child)
                        && !covered_of(eng, ctx, child)
                            .iter()
                            .any(|x| tables.contains(x))
                });
                if let Some((child, _)) = blocker {
                    return Err(exec_err(
                        "2BP01",
                        format!(
                            "cannot truncate a table referenced in a foreign key constraint (\"{}\" references \"{}\")",
                            child, t
                        ),
                    ));
                }
            }
        }
    }
    for t in &targets {
        require_table_priv(eng, ctx, t, crate::storage::PRIV_TRUNCATE, "TRUNCATE")?;
        if eng
            .db
            .find_table(t, ctx.snap, &ctx.all_xids, ctx.session)
            .is_none()
        {
            return Err(exec_err(
                "42P01",
                format!("relation \"{}\" does not exist", t),
            ));
        }
    }
    // v0.69: expand partitioned tables to their descendant leaves
    // (PG's TRUNCATE propagates to partitions).
    let mut expanded: Vec<String> = Vec::new();
    for t in &targets {
        let leaves = collect_partition_leaves(&eng.db, t, ctx.snap, ctx.own, ctx.session);
        // If it's not partitioned, collect_partition_leaves returns [t].
        // If it is, it returns the leaves. We want the leaves in both
        // cases (for a non-partitioned table, the "leaf" is itself).
        expanded.extend(leaves);
        // v2.56: PG's TRUNCATE also truncates inheritance descendants
        // (truncate.c: the named relation's whole inheritance tree is
        // truncated unless ONLY is given; this engine's TRUNCATE has
        // no ONLY form). Exposed by generated_virtual: TRUNCATE gtest1
        // must clear gtest1_1 / gtestx rows before the COPY section.
        for d in eng
            .db
            .inheritance_descendants(t, ctx.snap, ctx.own, ctx.session)
        {
            expanded.extend(collect_partition_leaves(
                &eng.db,
                &d,
                ctx.snap,
                ctx.own,
                ctx.session,
            ));
        }
    }
    // Deduplicate (a table might appear via CASCADE and as a partition).
    expanded.sort();
    expanded.dedup();
    let targets = expanded;
    // Delete every visible row, staging the same WriteOps as DELETE so
    // ROLLBACK / ROLLBACK TO SAVEPOINT restore the table exactly.
    // v0.37: TRUNCATE also clears each table's toast data, like PG.
    let mut delete_targets: Vec<String> = targets.clone();
    for t in &targets {
        let tr = eng
            .db
            .find_table(t, ctx.snap, &ctx.all_xids, ctx.session)
            .map(|tt| tt.toast_relid)
            .unwrap_or(0);
        if tr != 0 {
            if let Some(tn) = toast_table_name_by_oid(eng, tr, ctx.snap, ctx.own) {
                delete_targets.push(tn);
            }
        }
    }
    for table in &delete_targets {
        let plan: Vec<(u64, u64)> = {
            let t = eng
                .db
                .find_table(table, ctx.snap, &ctx.all_xids, ctx.session)
                .expect("table checked above; engine lock held throughout");
            let mut plan = Vec::new();
            for rv in t
                .rows
                .iter()
                .filter(|r| row_visible(r, ctx.snap, &ctx.all_xids))
            {
                check_write_conflict(eng, rv.xmax, ctx.level)?;
                check_row_lock(eng, table, rv.id, ctx.own)?;
                plan.push((rv.id, rv.xmax));
            }
            plan
        };
        let t = eng
            .db
            .find_table_mut(table, ctx.snap, &ctx.all_xids, ctx.session)
            .expect("table checked above; engine lock held throughout");
        for (id, prev_xmax) in plan {
            let pos = t
                .row_pos(id)
                .expect("row version still present; engine lock held throughout");
            t.rows[pos].xmax = ctx.write_xid;
            ctx.writes.push(WriteOp::DeleteRow {
                table: table.to_string(),
                row_id: id,
                prev_xmax,
            });
        }
    }
    // v2.34: pg_stat — each truncated relation starts a new
    // counter generation in this transaction.
    {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for name in targets.iter().chain(tables.iter()) {
            let key = rel_key(&eng.db, ctx.snap, ctx.own, ctx.session, name);
            if seen.insert(key.clone()) {
                record_truncate(eng, ctx.session, ctx.own, &key);
            }
        }
    }
    Ok(ExecResult::Command {
        tag: "TRUNCATE TABLE".to_string(),
    })
}

pub(crate) fn exec_drop(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    names: &[String],
    if_exists: bool,
    cascade: bool,
) -> Result<ExecResult, ExecError> {
    // v0.72: PG resolves every name before dropping, and a partition
    // dropped implicitly with its parent is not an error when also
    // named explicitly (performMultipleDeletions deletes each object
    // once). Track statement-level drops and skip repeats.
    let mut dropped: std::collections::HashSet<String> = std::collections::HashSet::new();
    // v2.05: the full statement set — FK references FROM a table that
    // is itself being dropped by this statement do not block (PG19
    // performMultipleDeletions resolves dependencies across the
    // whole DROP list; alter_table check_fk_presence / attbl+atref).
    // v2.15: the set closes over partition trees — a listed
    // partitioned table's descendants are dropped with it, so FKs
    // held by those descendants (e.g. clones an ATTACH merged in)
    // are internal to the statement too.
    let mut stmt_set: std::collections::HashSet<String> = names.iter().cloned().collect();
    for name in names {
        for d in crate::exec::alter::partition_descendants(eng, ctx, name) {
            stmt_set.insert(d);
        }
    }
    // v2.55: the dep scan iterates tables-map keys (storage form),
    // while the statement names arrive as written — register the
    // storage key of every member too, or a co-dropped table in a
    // non-default schema looks like an external dependent
    // (DROP TABLE pt, ref under search_path=fkpart9 → 2BP01).
    {
        let keys: Vec<String> = stmt_set
            .iter()
            .map(|n| eng.db.table_storage_key(n))
            .collect();
        stmt_set.extend(keys);
    }
    // v2.37: policies on OTHER tables whose quals reference a table
    // being dropped are pg_depend dependencies (PG19): RESTRICT
    // fails 2BP01; CASCADE drops the policies first.
    for name in names {
        let refs = crate::exec::policies_referencing_rel(eng, ctx, name);
        let external: Vec<&(String, String)> =
            refs.iter().filter(|(t, _)| !stmt_set.contains(t)).collect();
        if !external.is_empty() {
            if !cascade {
                let (t, p) = external[0];
                return Err(exec_err(
                    "2BP01",
                    format!(
                        "cannot drop table {} because policy {} on table {} depends on it",
                        name.rsplit('.').next().unwrap_or(name),
                        p,
                        t
                    ),
                ));
            }
            for (t, p) in external {
                crate::exec::drop_policy_internal(eng, ctx, t, p)?;
            }
        }
    }
    for name in names {
        if dropped.contains(name) {
            continue;
        }
        drop_one_table(eng, ctx, name, if_exists, cascade, &mut dropped, &stmt_set)?;
    }
    // v1.96 finishing pass: schema attribution dies with the table.
    for name in &dropped {
        forget_obj_schema(eng, ctx, name);
    }
    // v2.19: the relation's rules die with it (PG: pg_rewrite rows
    // are dependencies of the relation).
    for name in &dropped {
        crate::exec::rules::clear_rules(ctx, eng, name);
    }
    // v2.34: pg_stat — dropped relations lose their xact stats
    // entry now and their committed entry at commit (pgstat.rs).
    for name in &dropped {
        let key = rel_key(&eng.db, ctx.snap, ctx.own, ctx.session, name);
        note_drop_rel(eng, ctx.session, ctx.own, &key);
    }
    Ok(ExecResult::Command {
        tag: "DROP TABLE".to_string(),
    })
}

/// v0.65: drop a serial backing sequence when its table is dropped
/// (PG's OWNED BY / DEPENDENCY_AUTO behavior). Owned sequences are
/// dropped unconditionally with their table, like PG — even if another
/// table's DEFAULT references the sequence (that default simply breaks,
/// as in PG). No-op when already gone.
pub(crate) fn drop_serial_sequence(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    seq: &str,
) -> Result<(), ExecError> {
    if eng.db.find_sequence(seq, ctx.snap, ctx.own).is_none() {
        return Ok(());
    }
    // Same drop mechanics as exec_drop_sequence (no separate ownership
    // check: the sequence was created with the table by the same role).
    let versions = eng.db.sequences.get_mut(seq).expect("visible above");
    let cur = versions
        .iter_mut()
        .find(|s| crate::storage::seq_visible(s, ctx.snap, ctx.own))
        .expect("visible above");
    let prev = cur.clone();
    cur.dropped_xmax = ctx.own;
    ctx.writes.push(WriteOp::DropSequence {
        name: seq.to_string(),
        seq: prev,
    });
    Ok(())
}

/// v0.65: collect the names of sequences explicitly owned by a table's
/// serial columns (PG's DEPENDENCY_AUTO). Never infers from nextval()
/// default text: user sequences referenced by explicit DEFAULT
/// nextval() have `owned_by = None` and survive DROP TABLE.
/// `temp_session` isolates temp-table sequences by session.
pub(crate) fn owned_seqs_of(
    eng: &Engine,
    ctx: &StmtCtx,
    table: &str,
    temp_session: Option<u64>,
) -> Vec<String> {
    let target_key = eng.db.table_storage_key(table);
    let mut out = Vec::new();
    for (name, versions) in &eng.db.sequences {
        if let Some(s) = versions
            .iter()
            .find(|s| crate::storage::seq_visible(s, ctx.snap, ctx.own))
        {
            if let Some((t, _, sess)) = &s.owned_by {
                // v2.55 finisher: owned_by records the table name as
                // the CREATE path spelled it (creation-qualified);
                // DROP may spell it bare — compare in key space.
                if (t == table || eng.db.table_storage_key(t) == target_key)
                    && *sess == temp_session
                {
                    out.push(name.clone());
                }
            }
        }
    }
    out.sort();
    out
}

/// Drop a single table with dependency handling.
pub(crate) fn drop_one_table(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_exists: bool,
    cascade: bool,
    dropped: &mut std::collections::HashSet<String>,
    stmt_set: &std::collections::HashSet<String>,
) -> Result<(), ExecError> {
    // v0.11: only the owner (or a superuser) may drop a table.
    require_table_owner(eng, ctx, name)?;
    // v0.69: recursive DROP for partitioned tables (PG drops all
    // partitions). Do this before the temp/permanent split so temp
    // partitioned tables work too.
    let children: Vec<String> = eng
        .db
        .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
        .and_then(|t| t.partition.as_ref())
        .map(|p| p.children.clone())
        .unwrap_or_default();
    for child in &children {
        // v2.55 finisher: a child dropped by an earlier statement
        // whose unlink missed (pre-fix state, or a spelling the
        // unlink could not canonicalize) must not brick the parent
        // drop — PG's catalog simply has no such row. Skip only
        // when an entry exists but no version is visible (i.e. it
        // really was dropped); a child with NO entry at all keeps
        // the hard error below, which is a genuine resolution bug.
        if eng
            .db
            .find_table(child, ctx.snap, &ctx.all_xids, ctx.session)
            .is_none()
        {
            let ck = eng.db.table_storage_key(child);
            let leaf = child.rsplit('.').next().unwrap_or(child);
            let entry_exists = eng.db.tables.contains_key(&ck)
                || eng
                    .db
                    .tables
                    .keys()
                    .any(|k| k.rsplit('.').next().unwrap_or(k) == leaf);
            if entry_exists {
                continue;
            }
        }
        // Recurse (the child may itself be partitioned).
        drop_one_table(eng, ctx, child, false, cascade, dropped, stmt_set)?;
    }
    // v0.22: DROP resolves a session-local temp table first (PostgreSQL
    // semantics): dropping it reveals any permanent table of the same
    // name. The permanent table is untouched.
    let temp_prev: Option<Table> = eng
        .db
        .temp_tables
        .get_mut(&ctx.session)
        .and_then(|tmps| tmps.remove(name));
    if let Some(prev) = temp_prev {
        // Clean up the now-empty session map.
        if eng
            .db
            .temp_tables
            .get(&ctx.session)
            .is_some_and(|tmps| tmps.is_empty())
        {
            eng.db.temp_tables.remove(&ctx.session);
        }
        // v0.65: drop the temp table's explicitly-owned serial
        // sequences (session-isolated via owned_by).
        let serial_seqs = owned_seqs_of(eng, ctx, name, Some(ctx.session));
        // v0.70: detach a dropped temp partition child from its
        // parent's children list (a permanent parent gets a versioned,
        // undoable link update; a temp parent is session-local).
        let temp_part_parent = prev.partition.as_ref().and_then(|p| p.parent.clone());
        ctx.writes.push(WriteOp::DropTempTable {
            session: ctx.session,
            name: name.to_string(),
            prev: Some(prev),
        });
        if let Some(parent_name) = temp_part_parent {
            if eng.db.is_temp_table(ctx.session, &parent_name) {
                // v2.55 finisher: children are recorded under their
                // storage key; the DROP may spell the child bare —
                // compare in storage-key space or the unlink misses
                // and the parent keeps a phantom child. (Computed
                // before the mutable borrow of the parent.)
                let nk = eng.db.table_storage_key(name);
                let child_keys: Vec<String> = {
                    let pp = eng
                        .db
                        .find_table(&parent_name, ctx.snap, &ctx.all_xids, ctx.session);
                    pp.and_then(|t| t.partition.as_ref())
                        .map(|pi| {
                            pi.children
                                .iter()
                                .map(|c| eng.db.table_storage_key(c))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                if let Some(pp) =
                    eng.db
                        .find_table_mut(&parent_name, ctx.snap, &ctx.all_xids, ctx.session)
                {
                    if let Some(pi) = pp.partition.as_mut() {
                        let mut i = 0;
                        pi.children.retain(|_| {
                            let keep = child_keys.get(i) != Some(&nk);
                            i += 1;
                            keep
                        });
                    }
                }
            } else {
                parent_link_child(eng, ctx, &parent_name, name, false);
            }
        }
        for seq_name in &serial_seqs {
            drop_serial_sequence(eng, ctx, seq_name)?;
        }
        // Drop the temp table's indexes with it (statement-atomic via
        // their own write ops, like the permanent path below).
        // v0.22: temp tables never own global indexes (their constraints
        // are enforced by scan and CREATE INDEX on them is rejected), so
        // there is nothing to drop here. Dropping "the temp table's
        // indexes" by table name would delete a same-named permanent
        // table's indexes — that block was removed for exactly this
        // reason.
        // v2.34: temp tables DO own session-local indexes now
        // (explicit CREATE INDEX since v0.87, constraint indexes
        // since v2.34) in temp_indexes[session]; they die with
        // the table, marked + logged exactly like DROP INDEX.
        let temp_ix_names: Vec<String> = eng
            .db
            .temp_indexes
            .get(&ctx.session)
            .map(|m| {
                m.iter()
                    .filter(|(_, ix)| ix.def.table == name)
                    .map(|(n, _)| n.clone())
                    .collect()
            })
            .unwrap_or_default();
        for ix_name in temp_ix_names {
            let snapshot = eng
                .db
                .temp_indexes
                .get(&ctx.session)
                .and_then(|m| m.get(&ix_name))
                .cloned();
            if let Some(snapshot) = snapshot {
                if let Some(m) = eng.db.temp_indexes.get_mut(&ctx.session) {
                    if let Some(ix) = m.get_mut(&ix_name) {
                        ix.def.dropped_xmax = ctx.own;
                    }
                }
                ctx.writes.push(WriteOp::DropTempIndex {
                    session: ctx.session,
                    name: ix_name,
                    index: snapshot,
                });
            }
        }
        // v0.72: record the statement-level drop (multi-name DROP).
        dropped.insert(name.to_string());
        return Ok(());
    }
    // Find the visible version first (immutable) for the conflict check,
    // then mutate. A DROP of a table dropped by a not-yet-visible
    // transaction behaves like the row case (40001 under RR/SERIALIZABLE).
    let prev_xmax = {
        let t = eng
            .db
            .find_table(name, ctx.snap, &ctx.all_xids, ctx.session);
        match t {
            None if if_exists => return Ok(()),
            None => {
                return Err(exec_err(
                    "42P01",
                    format!("table \"{}\" does not exist", name),
                ));
            }
            Some(t) => {
                if t.dropped_xmax != 0
                    && t.dropped_xmax != ctx.own
                    && eng.xid_committed(t.dropped_xmax)
                {
                    return Err(exec_err(
                        "40001",
                        "could not serialize access due to concurrent update",
                    ));
                }
                t.dropped_xmax
            }
        }
    };
    // v2.16: PG19 — inheritance children depend on their parent:
    // without CASCADE the drop is refused (2BP01); with CASCADE
    // the whole inheritance subtree is dropped.
    {
        let base = name.rsplit('.').next().unwrap_or(name);
        let mut inh_children: Vec<String> = Vec::new();
        for k in eng.db.tables.keys() {
            // Children dropped by this same statement are not
            // blockers (PG performMultipleDeletions semantics,
            // like the FK scan below).
            if k == name || dropped.contains(k) || stmt_set.contains(k) {
                continue;
            }
            if let Some(t) = eng.db.find_table(k, ctx.snap, &ctx.all_xids, ctx.session) {
                if t.inherits
                    .iter()
                    .any(|p| p == name || p.rsplit('.').next().unwrap_or(p) == base)
                {
                    inh_children.push(k.clone());
                }
            }
        }
        if !inh_children.is_empty() {
            if !cascade {
                return Err(exec_err(
                    "2BP01",
                    format!(
                        "cannot drop table {} because {} depends on it",
                        name, inh_children[0]
                    ),
                ));
            }
            for child in &inh_children {
                // v2.16: diamond inheritance — a child reachable
                // from two parents in the cascade may already be
                // dropped by an earlier sibling's recursion.
                if dropped.contains(child) {
                    continue;
                }
                drop_one_table(eng, ctx, child, false, true, dropped, stmt_set)?;
            }
        }
    }
    // Dependency scan: FKs from other tables, and views.
    // v2.05: a referencing table that this same statement drops
    // (named in the list, or a partition child already dropped by
    // the recursion above) is not a blocker — its FK dies with it.
    let mut dep_fks: Vec<(String, String)> = Vec::new();
    // v2.55: compare in storage-key space (see exec_drop).
    let name_key = eng.db.table_storage_key(name);
    for (tname, vs) in &eng.db.tables {
        if tname == &name_key || stmt_set.contains(tname) || dropped.contains(tname) {
            continue;
        }
        let Some(ot) = vs
            .iter()
            .find(|t| crate::storage::table_visible(t, ctx.snap, &ctx.all_xids))
        else {
            continue;
        };
        for fk in &ot.fks {
            if fk.ref_table == name || eng.db.table_storage_key(&fk.ref_table) == name_key {
                dep_fks.push((tname.clone(), fk.name.clone()));
            } else if !stmt_set.contains(&fk.ref_table)
                && !stmt_set.contains(&eng.db.table_storage_key(&fk.ref_table))
            {
                // v2.48: an FK referencing a partitioned table has a
                // per-partition dependency on every partition of that
                // table (PG19's cloned pg_constraint rows), so
                // dropping any partition of the referenced root is
                // blocked too (foreign_key.sql droppk section).
                let mut anc = eng
                    .db
                    .find_table(name, ctx.snap, &ctx.all_xids, ctx.session)
                    .and_then(|t| t.partition.as_ref())
                    .and_then(|p| p.parent.clone());
                while let Some(a) = anc {
                    if a == fk.ref_table || a == eng.db.table_storage_key(&fk.ref_table) {
                        dep_fks.push((tname.clone(), fk.name.clone()));
                        break;
                    }
                    anc = eng
                        .db
                        .find_table(&a, ctx.snap, &ctx.all_xids, ctx.session)
                        .and_then(|t| t.partition.as_ref())
                        .and_then(|p| p.parent.clone());
                }
            }
        }
    }
    let mut dep_views: Vec<String> = Vec::new();
    for (vname, vs) in &eng.db.views {
        if vs.iter().any(|v| {
            crate::storage::view_visible(v, ctx.snap, ctx.own) && v.deps.iter().any(|d| d == name)
        }) {
            dep_views.push(vname.clone());
        }
    }
    if !cascade && (!dep_fks.is_empty() || !dep_views.is_empty()) {
        let first = dep_fks
            .first()
            .map(|(_, f)| f.as_str())
            .or(dep_views.first().map(|s| s.as_str()))
            .unwrap_or("?");
        return Err(exec_err(
            "2BP01",
            format!("cannot drop table {} because {} depends on it", name, first),
        ));
    }
    // CASCADE: drop dependent views and FKs first. PG's cascade
    // is transitive: a view depending on a dropped view goes too
    // (v2.14; the updatable_views check-option section chains
    // base_tbl -> rw_view1 -> rw_view2).
    {
        let mut stack: Vec<String> = dep_views.clone();
        let mut seen: std::collections::HashSet<String> = dep_views.iter().cloned().collect();
        let mut ordered: Vec<String> = Vec::new();
        while let Some(v) = stack.pop() {
            ordered.push(v.clone());
            for (vname, vs) in &eng.db.views {
                if seen.contains(vname) {
                    continue;
                }
                if vs.iter().any(|vd| {
                    crate::storage::view_visible(vd, ctx.snap, ctx.own)
                        && vd.deps.iter().any(|d| d == &v)
                }) {
                    seen.insert(vname.clone());
                    stack.push(vname.clone());
                }
            }
        }
        for v in &ordered {
            drop_view_internal(eng, ctx, v)?;
        }
    }
    for (tname, fk_name) in &dep_fks {
        // The referencing table may itself have been dropped by an
        // earlier CASCADE in this same statement.
        if eng
            .db
            .find_table(tname, ctx.snap, &ctx.all_xids, ctx.session)
            .is_some()
        {
            alter_drop_constraint_internal(eng, ctx, tname, fk_name)?;
        }
    }
    // v0.65: collect explicitly-owned serial sequences first (PG's
    // DEPENDENCY_AUTO; never inferred from defaults). Done before the
    // mutable table borrow below.
    let serial_seqs = owned_seqs_of(eng, ctx, name, None);
    // v2.55 finisher: resolve the storage key BEFORE the mutable
    // borrow and the dropped_xmax marking below (a version dropped
    // by `own` is invisible to the resolver — see the DropView
    // order rule in drop_view_internal).
    let drop_key = eng
        .db
        .resolve_table_key(name, ctx.snap, &ctx.all_xids)
        .unwrap_or_else(|| eng.db.table_storage_key(name));
    let t = eng
        .db
        .find_table_mut(name, ctx.snap, &ctx.all_xids, ctx.session)
        .expect("table still visible; engine lock held throughout");
    // v0.37: dropping a table drops its toast table too (like PG).
    let toast_relid = t.toast_relid;
    // v0.70: remember the partition parent (if any) so the dropped
    // child can be detached from its children list below.
    let part_parent = t.partition.as_ref().and_then(|p| p.parent.clone());
    t.dropped_xmax = ctx.own;
    // v2.55 fix round: record the storage key (undo and the WAL
    // converter index `tables` by this name; the as-written
    // spelling misses for schema-qualified tables).
    ctx.writes.push(WriteOp::DropTable {
        name: drop_key,
        prev_xmax,
    });
    // v0.70: detach a dropped partition child from its parent's
    // children list (transactionally, so ROLLBACK re-links it). The
    // recursive DROP above already dropped this table's own children.
    if let Some(parent_name) = part_parent {
        if eng.db.is_temp_table(ctx.session, &parent_name) {
            // v2.55 finisher: same key-space unlink as the temp path
            // above (children recorded under storage keys; the DROP
            // may spell the child bare).
            let nk = eng.db.table_storage_key(name);
            let child_keys: Vec<String> = {
                let pp = eng
                    .db
                    .find_table(&parent_name, ctx.snap, &ctx.all_xids, ctx.session);
                pp.and_then(|t| t.partition.as_ref())
                    .map(|pi| {
                        pi.children
                            .iter()
                            .map(|c| eng.db.table_storage_key(c))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            if let Some(pp) =
                eng.db
                    .find_table_mut(&parent_name, ctx.snap, &ctx.all_xids, ctx.session)
            {
                if let Some(pi) = pp.partition.as_mut() {
                    let mut i = 0;
                    pi.children.retain(|_| {
                        let keep = child_keys.get(i) != Some(&nk);
                        i += 1;
                        keep
                    });
                }
            }
        } else {
            parent_link_child(eng, ctx, &parent_name, name, false);
        }
    }
    // v0.65: dropping a table drops its owned serial sequences.
    for seq_name in &serial_seqs {
        drop_serial_sequence(eng, ctx, seq_name)?;
    }
    if toast_relid != 0 {
        // Find the toast table's name by OID (visible version).
        if let Some(tn) = toast_table_name_by_oid(eng, toast_relid, ctx.snap, ctx.own) {
            let tt_prev_xmax = eng
                .db
                .find_table(&tn, ctx.snap, &ctx.all_xids, ctx.session)
                .map(|tt| tt.dropped_xmax)
                .unwrap_or(0);
            if let Some(tt) = eng
                .db
                .find_table_mut(&tn, ctx.snap, &ctx.all_xids, ctx.session)
            {
                tt.dropped_xmax = ctx.own;
                ctx.writes.push(WriteOp::DropTable {
                    name: tn,
                    prev_xmax: tt_prev_xmax,
                });
            }
        }
    }
    // v0.8: dropping a table drops its indexes with it. Each index drop
    // is its own write op (snapshotting the definition) so ROLLBACK
    // restores them and the WAL replays them.
    let idx_names: Vec<String> = eng
        .db
        .visible_indexes_for(name, ctx.snap, &ctx.all_xids, ctx.session)
        .iter()
        .map(|ix| ix.def.name.clone())
        .collect();
    for iname in idx_names {
        // v2.55: drop by storage key — the bare def name is
        // ambiguous when several schemas hold a same-named index
        // (DROP SCHEMA fkpart0..3 CASCADE died on "pkey_pkey").
        let key = eng.db.index_storage_key(name, &iname);
        drop_index_internal(eng, ctx, &key)?;
    }
    // v0.72: record the statement-level drop (multi-name DROP).
    dropped.insert(name.to_string());
    Ok(())
}
