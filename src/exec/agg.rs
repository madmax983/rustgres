// v1.78 mechanical split: moved verbatim from src/exec.rs (33133-35927).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// Aggregation (v0.6)
// ---------------------------------------------------------------------------

/// v0.94: canonical exact-numeric encoding for [`value_key`], via
/// `Numeric::hash_key`: (special, negative, decimal magnitude digits,
/// scale). Equal numerics (per `Numeric::cmp`) share one encoding —
/// `1::int`, `1::bigint`, `1.0::numeric` group together — and NaN /
/// +Infinity / -Infinity stay distinct, matching PG19's hash_numeric
/// (trailing zeros omitted from the hash input; specials hashed by
/// kind).
pub(crate) fn value_key_numeric(out: &mut Vec<u8>, n: &crate::storage::Numeric) {
    let (special, neg, mag, scale) = n.hash_key();
    out.push(special);
    out.push(neg as u8);
    // v1.70: `mag` avoids a `BigUint` entirely for the common case
    // (see `Numeric::hash_key`/`NumKeyMag`); both arms render the exact
    // same digit string for equal magnitudes (no leading zeros, "0" for
    // zero), so the encoded bytes are unchanged either way.
    match &mag {
        crate::storage::NumKeyMag::Small(v) => {
            // Render into a stack buffer instead of `v.to_string()`:
            // this runs once per exact-numeric value hashed into a
            // GROUP BY/DISTINCT/ORDER BY/hash-join key, so the heap
            // allocation `to_string()` costs here was a per-row tax
            // on every such key, not a one-off. u128::MAX is 39
            // decimal digits.
            let mut buf = [0u8; 39];
            let mut end = buf.len();
            let mut rem = *v;
            loop {
                end -= 1;
                buf[end] = b'0' + (rem % 10) as u8;
                rem /= 10;
                if rem == 0 {
                    break;
                }
            }
            let digits = &buf[end..];
            out.extend_from_slice(&(digits.len() as u64).to_be_bytes());
            out.extend_from_slice(digits);
        }
        crate::storage::NumKeyMag::Big(b) => {
            let digits = b.to_decimal_string();
            out.extend_from_slice(&(digits.len() as u64).to_be_bytes());
            out.extend_from_slice(digits.as_bytes());
        }
    }
    out.extend_from_slice(&scale.to_be_bytes());
}

/// Append a canonical byte key for a value (for GROUP BY / DISTINCT).
/// Floats hash canonically so NaN groups with NaN and -0.0 with 0.0,
/// like Postgres (PG19 hashfloat4/hashfloat8).
/// Hash key for GROUP BY / DISTINCT. Exact numerics (int2/int4/int8/
/// numeric) canonicalize via `Numeric::hash_key` — (special, sign,
/// magnitude, scale) with trailing zeros stripped — so `1::int`,
/// `1::bigint` and `1.0::numeric` group together, and NaN/+Inf/-Inf
/// stay distinct (PG19 hash_numeric semantics).
pub(crate) fn value_key(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0),
        Value::SmallInt(i) => {
            out.push(8);
            value_key_numeric(out, &crate::storage::Numeric::new(*i as i128, 0));
        }
        Value::Int(i) => {
            out.push(8);
            value_key_numeric(out, &crate::storage::Numeric::new(*i as i128, 0));
        }
        Value::BigInt(i) => {
            out.push(8);
            value_key_numeric(out, &crate::storage::Numeric::new(*i as i128, 0));
        }
        Value::Numeric(n) => {
            out.push(8);
            value_key_numeric(out, n);
        }
        Value::Float4(f) => {
            out.push(2);
            // v0.94: canonicalized like the hash-join key: -0.0
            // groups with 0.0, all NaNs group together (PG19
            // hashfloat4).
            out.extend_from_slice(&canon_float_key(*f as f64).to_be_bytes());
        }
        Value::Float(f) => {
            out.push(2);
            // v0.94: see Float4.
            out.extend_from_slice(&canon_float_key(*f).to_be_bytes());
        }
        Value::Text(s) => {
            out.push(3);
            out.extend_from_slice(&(s.len() as u64).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        // v0.35: bpchar groups by its significant (rtrimmed) content, so
        // 'ab'::char(3) and 'ab'::text group together, like PG's
        // trailing-space-insensitive bpchar equality.
        Value::BpChar(s) => {
            out.push(3);
            let t = crate::storage::rtrim_spaces(s);
            out.extend_from_slice(&(t.len() as u64).to_be_bytes());
            out.extend_from_slice(t.as_bytes());
        }
        Value::Bool(b) => {
            out.push(4);
            out.push(*b as u8);
        }
        Value::Date(d) => {
            out.push(9);
            out.extend_from_slice(&d.to_be_bytes());
        }
        Value::Timestamp(m) => {
            out.push(10);
            out.extend_from_slice(&m.to_be_bytes());
        }
        Value::Timestamptz(m) => {
            out.push(11);
            out.extend_from_slice(&m.to_be_bytes());
        }
        Value::Bytea(b) => {
            out.push(12);
            out.extend_from_slice(&(b.len() as u64).to_be_bytes());
            out.extend_from_slice(b);
        }
        // v1.39: bit strings group by (bitlen, bytes) — the bit
        // length matters because trailing bits are padding.
        Value::BitString(b) => {
            out.push(18);
            out.extend_from_slice(&b.bitlen.to_be_bytes());
            out.extend_from_slice(&b.bytes);
        }
        Value::Uuid(u) => {
            out.push(13);
            out.extend_from_slice(u);
        }
        // v0.64: pg_lsn groups by its u64 value.
        Value::PgLsn(lsn) => {
            out.push(15);
            out.extend_from_slice(&lsn.to_be_bytes());
        }
        // v1.40: tid groups by (block, offset).
        Value::Tid(b, o) => {
            out.push(19);
            out.extend_from_slice(&b.to_be_bytes());
            out.extend_from_slice(&o.to_be_bytes());
        }
        // v1.83: jsonb groups by its semantic value (PG's jsonb hash
        // is over the canonical structure with numeric-value hashing),
        // so 1.0 and 1.00 land in the same group. A stored value that
        // fails to parse (unreachable via casts) keys by its text.
        // v1.85: jsonpath groups by its rendered text.
        Value::Jsonpath(s) => {
            out.push(21);
            out.extend_from_slice(s.as_bytes());
        }
        // v1.86: time groups by its micros; timetz by (micros,
        // offset) (PG timetz equality includes the zone); interval
        // groups by its comparison key (PG interval hash semantics:
        // equal intervals hash equal, and interval_eq is cmp-based).
        Value::Time(t) => {
            out.push(22);
            out.extend_from_slice(&t.to_be_bytes());
        }
        Value::TimeTz(t, off) => {
            out.push(23);
            out.extend_from_slice(&t.to_be_bytes());
            out.extend_from_slice(&off.to_be_bytes());
        }
        Value::Interval(iv) => {
            out.push(24);
            let (span, micros) = crate::datetime::interval_cmp_key_pub(iv);
            out.extend_from_slice(&span.to_be_bytes());
            out.extend_from_slice(&micros.to_be_bytes());
        }
        // v2.42: xml keys by its stored text (internal grouping key;
        // PG exposes no xml equality operator).
        Value::Xml(s) => {
            out.push(30);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Jsonb(s) => {
            out.push(20);
            match parse_jsonb(s) {
                Ok(v) => jsonb_semantic_key(&v, out),
                Err(_) => {
                    out.push(0);
                    out.extend_from_slice(s.as_bytes());
                }
            }
        }
        // v0.36: the one-byte "char" value groups by its byte.
        Value::SingleChar(b) => {
            out.push(14);
            out.push(*b);
        }
        // v0.73: records group by their field values (names do not
        // participate, like PG's record equality).
        Value::Record(fields) => {
            out.push(16);
            out.extend_from_slice(&(fields.len() as u64).to_be_bytes());
            for (_, f) in fields {
                value_key(f, out);
            }
        }
        // v0.79: arrays group by element type, dims and element keys
        // (PG's hash_array mixes the same inputs). NULL elements hash
        // distinctly from the string "NULL", like every other type.
        // v1.88: ranges group by (elem, name, bounds) via value keys.
        Value::Range(r) => {
            out.push(26);
            out.push(r.elem.code());
            out.extend_from_slice(r.name.as_deref().unwrap_or("").as_bytes());
            out.push(r.empty as u8);
            out.push(r.lo_inc as u8);
            out.push(r.hi_inc as u8);
            match &r.lo {
                Some(v) => value_key(v, out),
                None => out.push(0),
            }
            match &r.hi {
                Some(v) => value_key(v, out),
                None => out.push(0),
            }
        }
        Value::Multirange(m) => {
            out.push(27);
            out.push(m.elem.code());
            out.extend_from_slice(m.name.as_deref().unwrap_or("").as_bytes());
            out.extend_from_slice(&(m.ranges.len() as u64).to_be_bytes());
            for r in &m.ranges {
                value_key(&Value::Range(Box::new(r.clone())), out);
            }
        }
        // v1.94: tsvector/tsquery group by their canonical text
        // (injective on the normalized forms, and equality for both
        // types is structural).
        Value::TsVector(v) => {
            out.push(28);
            let t = crate::exec::tsearch::tsvector_to_text(v);
            out.extend_from_slice(&(t.len() as u64).to_be_bytes());
            out.extend_from_slice(t.as_bytes());
        }
        Value::TsQuery(q) => {
            out.push(29);
            let t = crate::exec::tsearch::tsquery_to_text(q);
            out.extend_from_slice(&(t.len() as u64).to_be_bytes());
            out.extend_from_slice(t.as_bytes());
        }
        Value::Array(a) => {
            out.push(17);
            out.push(a.elem as u8);
            out.extend_from_slice(&(a.dims.len() as u64).to_be_bytes());
            for d in &a.dims {
                out.extend_from_slice(&d.to_be_bytes());
            }
            for l in &a.lower {
                out.extend_from_slice(&l.to_be_bytes());
            }
            for e in &a.elems {
                value_key(e, out);
            }
        }
    }
}

/// Hash-group the rows, then evaluate the select list + HAVING per group.
/// With no GROUP BY and no input rows there is still exactly one (empty)
/// group, so `SELECT count(*)` returns 0 rather than no rows — like
/// Postgres. FOR UPDATE never reaches here (rejected in validation).
/// v0.78: resolve GROUP BY ordinals to select-list expressions, per
/// grouping set. PG19's parse analysis treats an integer literal in
/// GROUP BY as an ordinal reference to the select list (`GROUP BY 1`
/// groups by the first select item), never as a constant. Out-of-range
/// ordinals — and ordinals pointing at `*` items, whose star expansion
/// is unsupported in grouping keys — are 42803 ("GROUP BY position N
/// is not in select list"). With no GROUP BY at all there is a single
/// empty set (the v0.47 grand-total behavior).
pub(crate) fn resolve_grouping_sets(stmt: &SelectStmt) -> Result<Vec<Vec<Expr>>, ExecError> {
    resolve_grouping_sets_scoped(stmt, None)
}

/// v2.66: like `resolve_grouping_sets`, but with the FROM schema a
/// bare GROUP BY name that is NOT an input column resolves to a
/// unique output column alias (PG19 parse_agg / transformGroupClause:
/// input columns win, then output names), substituting the aliased
/// select expression.
pub(crate) fn resolve_grouping_sets_scoped(
    stmt: &SelectStmt,
    schema: Option<&[QCol]>,
) -> Result<Vec<Vec<Expr>>, ExecError> {
    fn resolve_one(
        stmt: &SelectStmt,
        set: &[Expr],
        schema: Option<&[QCol]>,
    ) -> Result<Vec<Expr>, ExecError> {
        let mut out = Vec::with_capacity(set.len());
        for g in set {
            // v2.66: output-alias resolution for bare unqualified names.
            if let (Expr::Column { table: None, name }, Some(schema)) = (g, schema) {
                let is_input = schema.iter().any(|c| c.name == *name);
                if !is_input {
                    let mut hits = stmt.items.iter().filter_map(|it| match it {
                        SelectItem::Expr {
                            expr,
                            alias: Some(a),
                        } if a == name => Some(expr),
                        _ => None,
                    });
                    if let (Some(e), None) = (hits.next(), hits.next()) {
                        out.push(e.clone());
                        continue;
                    }
                }
            }
            let ordinal = match g {
                Expr::Literal(Literal::Int(n) | Literal::BigInt(n)) => usize::try_from(*n).ok(),
                _ => None,
            };
            match ordinal {
                Some(n) if n >= 1 => match stmt.items.get(n - 1) {
                    Some(SelectItem::Expr { expr, .. }) => out.push(expr.clone()),
                    _ => {
                        return Err(exec_err(
                            "42803",
                            format!("GROUP BY position {n} is not in select list"),
                        ));
                    }
                },
                Some(n) => {
                    return Err(exec_err(
                        "42803",
                        format!("GROUP BY position {n} is not in select list"),
                    ));
                }
                None => out.push(g.clone()),
            }
        }
        Ok(out)
    }

    if stmt.group_by.is_empty() {
        return Ok(vec![Vec::new()]);
    }
    stmt.group_by
        .iter()
        .map(|set| resolve_one(stmt, set, schema))
        .collect()
}

/// v0.47: evaluate one GROUP BY key expression for a single input row,
/// expanding a top-level SRF call to its output values (PG19's
/// ProjectSet-below-Aggregate: one value per fanned-out row). Non-SRF
/// keys yield exactly one value.
pub(crate) fn eval_group_key_expanded(
    q: &mut Q,
    scopes: &[Scope],
    key: &Expr,
) -> Result<Vec<Value>, ExecError> {
    if let Expr::Func { name, args } = key {
        if is_builtin_srf(name) {
            let resolved = resolve_named_args_if_any(q.eng, name, args)?;
            let args: &[Expr] = &resolved;
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_expr(q, scopes, a)?);
            }
            return eval_srf_vals(q, name, &vals, args);
        }
    }
    Ok(vec![eval_expr(q, scopes, key)?])
}

/// v0.78: dispatcher for grouped aggregation. Plain `GROUP BY` (or no
/// GROUP BY) keeps the exact legacy single-set path; grouping-set
/// syntax (`()`, `ROLLUP`, `CUBE`, `GROUPING SETS`, `DISTINCT`) runs one
/// aggregation per set, with bare select-list columns not in the current
/// set evaluating to NULL (PG19 semantics). Non-trivial expressions over
/// unbound columns still raise 42803, like PG.
/// v1.26: PG19 LATERAL aggregate rule (`parse_agg.c`
/// `check_agglevels_and_constraints`). A LATERAL subquery is transformed
/// with the outer pstate's `p_expr_kind = EXPR_KIND_FROM_SUBSELECT`
/// (`parse_clause.c` `transformRangeSubselect`), and an aggregate call
/// whose argument references *any* outer-level variable (`min_varlevel
/// >= 1`) walks up to that pstate — PG19 rejects it with 42803
/// ("aggregate functions are not allowed in FROM clause of their own
/// query level"). Runs once at the top of `exec_agg` for the lateral
/// subquery's own level (the innermost marker whose lateral level is
/// this query, i.e. `marker.depth + 1 == q.depth`). Only aggregates at
/// this level are examined — subqueries are their own levels and get
/// their own check when their `exec_agg` runs (the marker lookup finds
/// the same marker for nested levels, and `ns_base` stays valid because
/// scopes are only appended). An argument resolving to any scope before
/// this level's own FROM scope (`si < ns_base + 1`, where `own` sits at
/// `ns_base + 1`) triggers the error. Unqualified columns resolve
/// innermost-first, so genuinely local aggregates are unaffected.
pub(crate) fn check_lateral_agg_args(
    q: &Q,
    outer: &[Scope],
    stmt: &SelectStmt,
    schema: &[QCol],
) -> Result<(), ExecError> {
    let marker = LATERAL_NS.with(|s| {
        s.borrow()
            .iter()
            .rev()
            .find(|(_, d)| *d + 1 == q.depth)
            .copied()
    });
    let Some((ns_base, _)) = marker else {
        return Ok(());
    };
    // This query level's scope chain: the lateral-visible scopes, then
    // this level's own FROM scope. Resolution is schema-only, so a dummy
    // row suffices (same approach as `is_group_bound`).
    let own = Scope {
        schema,
        row: &[],
        prov: None,
    };
    let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
    scopes.extend_from_slice(outer);
    scopes.push(own);
    // Mirror `is_agg_query`'s aggregate set: select items, HAVING,
    // ORDER BY, DISTINCT ON. `expr_walk` never descends into subquery
    // levels, so only this level's aggregates are seen.
    let mut aggs: Vec<&Expr> = Vec::new();
    for i in &stmt.items {
        if let SelectItem::Expr { expr, .. } = i {
            expr_walk(expr, &mut |x| {
                if matches!(x, Expr::Agg { .. }) {
                    aggs.push(x);
                }
            });
        }
    }
    if let Some(h) = &stmt.having {
        expr_walk(h, &mut |x| {
            if matches!(x, Expr::Agg { .. }) {
                aggs.push(x);
            }
        });
    }
    for o in &stmt.order_by {
        expr_walk(&o.expr, &mut |x| {
            if matches!(x, Expr::Agg { .. }) {
                aggs.push(x);
            }
        });
    }
    for e in &stmt.distinct_on {
        expr_walk(e, &mut |x| {
            if matches!(x, Expr::Agg { .. }) {
                aggs.push(x);
            }
        });
    }
    for agg in aggs {
        let Expr::Agg {
            arg, arg2, filter, ..
        } = agg
        else {
            continue;
        };
        // v1.29: FILTER is evaluated per input row like the aggregate
        // arguments, so its columns get the same lateral-level check.
        for a in [arg.as_deref(), arg2.as_deref(), filter.as_deref()]
            .into_iter()
            .flatten()
        {
            let mut cols: Vec<(Option<&str>, &str)> = Vec::new();
            expr_walk(a, &mut |c| {
                if let Expr::Column { table, name } = c {
                    cols.push((table.as_deref(), name.as_str()));
                }
            });
            for (table, name) in cols {
                // Unresolvable here is another error's business (42703
                // surfaces from evaluation); only a successful
                // outer-level resolution triggers 42803. `own` (this
                // level's FROM scope) sits at `ns_base + 1`; anything
                // before it is an outer query level.
                let Ok((si, _)) = resolve_col(&scopes, table, name) else {
                    continue;
                };
                if si < ns_base + 1 {
                    return Err(exec_err(
                        "42803",
                        "aggregate functions are not allowed in FROM clause of their own query level",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// v1.93: PG19 planner.c GROUP BY capability check. bit/varbit have
/// only a btree opclass (sort-only); xid has only a hash opclass
/// (hash-only). `create_grouping_sets_data` errors 0A000 when one
/// grouping set mixes both kinds, and the add_paths fallback errors
/// the same when grouping sets need a hash-only key re-sorted for an
/// ordered aggregate (the chained-hashagg path cannot re-aggregate).
/// The engine keeps its own hash capability for bit elsewhere — this
/// check emulates only PG's planner restriction, at exactly the two
/// corpus shapes:
/// (a) any single resolved set contains both a sort-only (bit) and a
///     hash-only (xid) key;
/// (b) grouping-sets mode with a hash-only key in any set while an
///     aggregate with ORDER BY is present.
pub(crate) fn check_groupby_capability_mix(
    q: &mut Q,
    outer: &[Scope],
    stmt: &SelectStmt,
    sets: &[Vec<Expr>],
    schema: &[QCol],
) -> Result<(), ExecError> {
    // Some(true) = sort-only (bit), Some(false) = hash-only (xid).
    let mut schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
    schemas.push(schema);
    // A parenthesized grouping element `(a, b)` parses as one Row
    // expression; classify each of its elements as its own key.
    fn key_kinds(q: &mut Q, schemas: &[&[QCol]], e: &Expr, out: &mut Vec<Option<bool>>) {
        if let Expr::Row(elems) = e {
            for el in elems {
                key_kinds(q, schemas, el, out);
            }
            return;
        }
        out.push(
            match expr_type(q.eng, q.snap, q.own, q.session, schemas, &[], &[], e) {
                Ok(ColType::Bit) => Some(true),
                Ok(ColType::Xid) => Some(false),
                _ => None,
            },
        );
    }
    // Flattened per-set key kinds (Row elements classified singly).
    let mut set_kinds: Vec<Vec<Option<bool>>> = Vec::with_capacity(sets.len());
    for set in sets {
        let mut kinds = Vec::new();
        for k in set {
            key_kinds(q, &schemas, k, &mut kinds);
        }
        set_kinds.push(kinds);
    }
    let err = || {
        exec_err_detail(
            "0A000",
            "could not implement GROUP BY",
            "Some of the datatypes only support hashing, while others only support sorting.",
        )
    };
    for kinds in &set_kinds {
        if kinds.contains(&Some(true)) && kinds.contains(&Some(false)) {
            return Err(err());
        }
    }
    if stmt.group_by_sets && set_kinds.iter().flatten().any(|k| *k == Some(false)) {
        let mut ordered_agg = false;
        let mut scan = |e: &Expr| {
            expr_walk(e, &mut |x| {
                if let Expr::Agg { agg_order_by, .. } = x {
                    if !agg_order_by.is_empty() {
                        ordered_agg = true;
                    }
                }
            });
        };
        for item in &stmt.items {
            if let SelectItem::Expr { expr, .. } = item {
                scan(expr);
            }
        }
        if let Some(h) = &stmt.having {
            scan(h);
        }
        for o in &stmt.order_by {
            scan(&o.expr);
        }
        if ordered_agg {
            return Err(err());
        }
    }
    Ok(())
}

pub(crate) fn exec_agg(
    q: &mut Q,
    outer: &[Scope],
    stmt: &SelectStmt,
    schema: &[QCol],
    rows: &[QRow],
    out_cols: &[(String, ColType)],
    // v0.10: deduplicated window specs for this query level.
    windows: &[ExecWindow],
) -> Result<Vec<OutRow>, ExecError> {
    // v1.26: PG19 LATERAL aggregate rule — an aggregate in a LATERAL
    // subquery whose argument references the parent query level is
    // 42803, raised before any grouping work.
    check_lateral_agg_args(q, outer, stmt, schema)?;
    let sets = resolve_grouping_sets_scoped(stmt, Some(schema))?;
    // v0.80: `GROUPING(...)` analysis — fewer than 32 arguments, each
    // matching a grouping expression of this query level (PG19
    // parse_agg.c). Validated once per statement, before any per-set
    // aggregation.
    validate_grouping_calls(stmt, schema, &sets, outer)?;
    // v1.93: PG19 planner GROUP BY capability mix (bit sort-only vs
    // xid hash-only) — 0A000 before any per-set aggregation.
    check_groupby_capability_mix(q, outer, stmt, &sets, schema)?;
    if !stmt.group_by_sets {
        debug_assert!(sets.len() <= 1);
        let set = sets.into_iter().next().unwrap_or_default();
        let saved = q.grouping_union.take();
        let r = exec_agg_one(
            q, outer, stmt, &set, schema, rows, out_cols, windows, None, None,
        );
        q.grouping_union = saved;
        return r;
    }
    // v2.66: a bare select column that resolves at this level but is
    // bound by NO grouping set (directly or via PK functional
    // dependency) is still 42803 (PG19) — the per-set NULL
    // substitution only covers columns bound by some other set.
    {
        let gscope = Scope {
            schema,
            row: &[],
            prov: None,
        };
        for item in &stmt.items {
            if let SelectItem::Expr {
                expr: Expr::Column { table, name },
                ..
            } = item
            {
                let bound_somewhere = sets.iter().any(|s| {
                    is_group_bound(s, schema, table.as_deref().unwrap_or(""), name)
                        || fd_bound_in_set(q, schema, s, table.as_deref().unwrap_or(""), name)
                });
                if !bound_somewhere && resolve_col(&[gscope], table.as_deref(), name).is_ok() {
                    return Err(exec_err(
                        "42803",
                        format!(
                            "column \"{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                            name
                        ),
                    ));
                }
            }
        }
    }
    // v2.66: per-set NULL semantics need the union of all sets visible
    // to eval_grouped while each set runs.
    let union: Vec<Expr> = sets.iter().flatten().cloned().collect();
    // v2.67: `exec_agg_one`'s per-row loop re-evaluates every grouping
    // key expression through `eval_expr` (scope resolution included)
    // once per set, even though CUBE/ROLLUP/GROUPING SETS sets share
    // the same handful of underlying key expressions across many sets
    // (e.g. `CUBE(a, b, c)`'s 8 sets reference `a` in 4 of them).
    // Evaluate each *distinct* key expression exactly once per row
    // here, then hand each set its own slice below -- unless some
    // set's key is a SRF, whose row fan-out needs the original
    // per-set evaluation (kept via `precomputed_keys: None`).
    let mut distinct_keys: Vec<Expr> = Vec::new();
    for e in sets.iter().flatten() {
        if !distinct_keys.contains(e) {
            distinct_keys.push(e.clone());
        }
    }
    let any_srf_key = distinct_keys
        .iter()
        .any(|g| matches!(g, Expr::Func { name, .. } if is_builtin_srf(name)));
    let row_vals: Option<Vec<Vec<Value>>> = if any_srf_key || distinct_keys.is_empty() {
        None
    } else {
        let mut vals = Vec::with_capacity(rows.len());
        for row in rows {
            let frame = Scope {
                schema,
                row: &row.cells,
                prov: Some(&row.prov),
            };
            let scopes_storage: Vec<Scope>;
            let scopes: &[Scope] = if outer.is_empty() {
                std::slice::from_ref(&frame)
            } else {
                let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                buf.extend_from_slice(outer);
                buf.push(frame);
                scopes_storage = buf;
                &scopes_storage
            };
            let mut row_v = Vec::with_capacity(distinct_keys.len());
            for g in &distinct_keys {
                row_v.push(eval_expr(q, scopes, g)?);
            }
            vals.push(row_v);
        }
        Some(vals)
    };
    let saved = q.grouping_union.take();
    let mut out = Vec::new();
    let mut result = Ok(());
    for set in &sets {
        let mut null_items = unbound_bare_columns(stmt, schema, set);
        // v2.66: a bare column functionally dependent on this set's
        // PK grouping columns is NOT a NULL item for this set — it
        // projects its (group-constant) value via eval_grouped's FD
        // arm.
        null_items.retain(|&i| {
            !matches!(stmt.items.get(i), Some(SelectItem::Expr {
                expr: Expr::Column { table, name }, ..
            }) if fd_bound_in_set(q, schema, set, table.as_deref().unwrap_or(""), name))
        });
        q.grouping_union = Some(union.clone());
        // v2.67: slice this set's precomputed key values out of the
        // shared per-row evaluation above, in `set`'s own order.
        let precomputed_keys: Option<Vec<Vec<Value>>> = row_vals.as_ref().map(|rv| {
            let positions: Vec<usize> = set
                .iter()
                .map(|g| distinct_keys.iter().position(|e| e == g).unwrap())
                .collect();
            rv.iter()
                .map(|row_v| positions.iter().map(|&p| row_v[p].clone()).collect())
                .collect()
        });
        match exec_agg_one(
            q,
            outer,
            stmt,
            set,
            schema,
            rows,
            out_cols,
            windows,
            Some(&null_items),
            precomputed_keys,
        ) {
            Ok(rows) => out.extend(rows),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    q.grouping_union = saved;
    result.map(|()| out)
}

/// v0.78: whether a bare column reference (qual, name) is bound by one
/// of the grouping key expressions — the binding half of
/// `grouped_col_value`, without the 42803 error. Column resolution is
/// schema-only, so a dummy scope with an empty row suffices.
pub(crate) fn is_group_bound(group_keys: &[Expr], schema: &[QCol], qual: &str, name: &str) -> bool {
    let gscope = Scope {
        schema,
        row: &[],
        prov: None,
    };
    let qual_opt = if qual.is_empty() { None } else { Some(qual) };
    let Ok((rsi, rci)) = resolve_col(&[gscope], qual_opt, name) else {
        return false;
    };
    for g in group_keys {
        match g {
            Expr::Column {
                table: gq,
                name: gn,
            } => {
                if let Ok((gsi, gci)) = resolve_col(&[gscope], gq.as_deref(), gn) {
                    if gsi == rsi && gci == rci {
                        return true;
                    }
                }
            }
            _ => {
                let probe = Expr::Column {
                    table: qual_opt.map(|s| s.to_string()),
                    name: name.to_string(),
                };
                if *g == probe {
                    return true;
                }
            }
        }
    }
    false
}

/// v0.78: select-item indices whose bare-column projection must yield
/// NULL for the given grouping set (PG19: grouping-set queries show
/// unbound columns as NULL). Only top-level `SelectItem::Expr` with a
/// bare `Expr::Column`, and the individual columns of `*` / `qual.*`
/// expansions, qualify; non-trivial expressions keep the 42803 check.
/// `SelectItem::Expr` entries are keyed by item index; `*`/`qual.*` by
/// `usize::MAX - schema_index` (disjoint from item indices).
/// v2.66: PG19 functional dependency — a column whose table's
/// PRIMARY KEY columns are all group-bound in `set` is itself bound
/// (every row of a group agrees on it). The qualifier must name the
/// base table directly (alias-indirect FD is not attempted).
pub(crate) fn fd_bound_in_set(
    q: &Q,
    schema: &[QCol],
    set: &[Expr],
    qual: &str,
    name: &str,
) -> bool {
    let gscope = Scope {
        schema,
        row: &[],
        prov: None,
    };
    let Ok((_, ci)) = resolve_col(
        &[gscope],
        if qual.is_empty() { None } else { Some(qual) },
        name,
    ) else {
        return false;
    };
    let tqual = &schema[ci].qual;
    let Some(table) = q.eng.db.find_table(tqual, q.snap, &q.all_xids, q.session) else {
        return false;
    };
    let Some(pk) = &table.pkey else {
        return false;
    };
    !pk.cols.is_empty()
        && pk
            .cols
            .iter()
            .all(|c| is_group_bound(set, schema, tqual, c))
}

pub(crate) fn unbound_bare_columns(
    stmt: &SelectStmt,
    schema: &[QCol],
    group_keys: &[Expr],
) -> std::collections::HashSet<usize> {
    let mut null_items = std::collections::HashSet::new();
    for (i, item) in stmt.items.iter().enumerate() {
        match item {
            SelectItem::Expr { expr, .. } => {
                if let Expr::Column { table, name } = expr {
                    if !is_group_bound(group_keys, schema, table.as_deref().unwrap_or(""), name) {
                        null_items.insert(i);
                    }
                }
            }
            SelectItem::CompositeStar(_) => {}
            SelectItem::All => {
                for (ci, c) in schema.iter().enumerate() {
                    if c.hidden {
                        continue;
                    }
                    if !is_group_bound(group_keys, schema, &c.qual, &c.name) {
                        null_items.insert(usize::MAX - ci);
                    }
                }
            }
            SelectItem::AllOf(qual) => {
                for i in qual_star_order(schema, qual) {
                    let c = &schema[i];
                    if !is_group_bound(group_keys, schema, qual, &c.name) {
                        null_items.insert(usize::MAX - i);
                    }
                }
            }
        }
    }
    null_items
}

pub(crate) fn exec_agg_one(
    q: &mut Q,
    outer: &[Scope],
    stmt: &SelectStmt,
    // v0.78: the grouping key expressions for this one grouping set.
    group_keys: &[Expr],
    schema: &[QCol],
    rows: &[QRow],
    out_cols: &[(String, ColType)],
    // v0.10: deduplicated window specs for this query level.
    windows: &[ExecWindow],
    // v0.78: `Some` only for grouping-set queries: select-item indices
    // (and star columns) that must project NULL instead of 42803.
    null_items: Option<&std::collections::HashSet<usize>>,
    // v2.67: `Some` only when the caller (exec_agg's grouping-sets
    // branch) already evaluated this set's key expressions once, up
    // front, shared across all sets -- see `exec_agg`. Skips the
    // per-row eval_expr/resolve_col loop below entirely.
    precomputed_keys: Option<Vec<Vec<Value>>>,
) -> Result<Vec<OutRow>, ExecError> {
    // Group rows by their GROUP BY key, remembering first-seen order.
    // v0.47: GROUP BY ordinals resolve to select-list expressions (PG19
    // parse analysis: `GROUP BY 1` groups by the first select item);
    // v0.78: resolved per grouping set by the caller.
    // v0.47: positions of top-level SRF calls in the grouping keys. When
    // non-empty, input rows fan out per PG19's ProjectSet-below-Aggregate
    // before grouping, and aggregates fold the expanded rows.
    // v0.47: membership test for the SRF key positions, indexed by group
    // key position.
    let mut is_srf_key = vec![false; group_keys.len()];
    for (i, g) in group_keys.iter().enumerate() {
        if matches!(g, Expr::Func { name, .. } if is_builtin_srf(name)) {
            is_srf_key[i] = true;
        }
    }
    // v0.47: when any grouping key is an SRF, input rows fan out per
    // PG19's ProjectSet-below-Aggregate before grouping, and aggregates
    // fold the expanded rows.
    let has_srf_keys = is_srf_key.iter().any(|&b| b);
    // Expanded working rows (materialized only when SRF keys exist) and
    // the per-row GROUP BY key values.
    let mut xrows: Vec<QRow> = Vec::new();
    let mut xkeys: Vec<Vec<Value>> = Vec::new();
    if let Some(pk) = precomputed_keys {
        xkeys = pk;
    } else {
        for row in rows.iter() {
            let frame = Scope {
                schema,
                row: &row.cells,
                // v1.13: tableoid in GROUP BY keys needs row provenance.
                prov: Some(&row.prov),
            };
            let scopes_storage: Vec<Scope>;
            let scopes: &[Scope] = if outer.is_empty() {
                std::slice::from_ref(&frame)
            } else {
                let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                buf.extend_from_slice(outer);
                buf.push(frame);
                scopes_storage = buf;
                &scopes_storage
            };
            if !has_srf_keys {
                // GROUP BY exprs cannot contain aggregates (validated).
                let mut key_vals = Vec::with_capacity(group_keys.len());
                for g in group_keys {
                    key_vals.push(eval_expr(q, scopes, g)?);
                }
                xkeys.push(key_vals);
            } else {
                // v0.47: SRF-in-GROUP-BY expansion (PG19 nodeProjectSet.c
                // `ExecProjectSRF`): each input row yields one row per SRF
                // element; the width is the max SRF width, exhausted SRFs
                // pad NULL, and an all-empty SRF set drops the row. Plain
                // key expressions repeat their value on every fanned-out row.
                let mut cols: Vec<Vec<Value>> = Vec::with_capacity(group_keys.len());
                let mut width = 0;
                for (ki, g) in group_keys.iter().enumerate() {
                    let vals = eval_group_key_expanded(q, scopes, g)?;
                    if is_srf_key[ki] {
                        width = width.max(vals.len());
                    }
                    cols.push(vals);
                }
                for k in 0..width {
                    let mut key_vals = Vec::with_capacity(group_keys.len());
                    for (ki, vals) in cols.iter().enumerate() {
                        if is_srf_key[ki] {
                            key_vals.push(vals.get(k).cloned().unwrap_or(Value::Null));
                        } else {
                            key_vals.push(vals[0].clone());
                        }
                    }
                    xrows.push(QRow {
                        cells: row.cells.clone(),
                        prov: row.prov.clone(),
                    });
                    xkeys.push(key_vals);
                }
            }
        }
    }
    let rows_eff: &[QRow] = if !has_srf_keys { rows } else { &xrows };
    // Group rows by their GROUP BY key, remembering first-seen order.
    let mut group_index: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<usize>)> = Vec::new();
    // v0.79: reused scratch buffer for the per-row key encoding -- only a
    // first-seen group's key needs its own allocation (cloned into
    // `group_index`); every repeat lookup reuses this same buffer instead
    // of allocating and growing a fresh `Vec<u8>` per row.
    let mut key_bytes: Vec<u8> = Vec::new();
    for (i, key_vals) in xkeys.iter().enumerate() {
        key_bytes.clear();
        for v in key_vals {
            value_key(v, &mut key_bytes);
        }
        match group_index.get(key_bytes.as_slice()) {
            Some(&gi) => groups[gi].1.push(i),
            None => {
                group_index.insert(key_bytes.clone(), groups.len());
                groups.push((key_vals.clone(), vec![i]));
            }
        }
    }
    if groups.is_empty() && group_keys.is_empty() {
        groups.push((Vec::new(), Vec::new()));
    }
    // v2.66: grouping-sets mode emits groups in key order (PG19's
    // GroupAggregate / GroupingSets nodes consume sorted input);
    // first-seen order breaks ORDER BY tie order against PG's
    // expected output. Plain GROUP BY keeps first-seen order.
    if null_items.is_some() && groups.len() > 1 {
        let mut keyed: Vec<(Vec<Value>, Vec<usize>)> = groups;
        let mut cmp_err: Option<ExecError> = None;
        keyed.sort_by(|a, b| {
            if cmp_err.is_some() {
                return std::cmp::Ordering::Equal;
            }
            for (x, y) in a.0.iter().zip(b.0.iter()) {
                match compare_values(x, y, false, None) {
                    Ok(std::cmp::Ordering::Equal) => continue,
                    Ok(o) => return o,
                    Err(e) => {
                        cmp_err = Some(e);
                        return std::cmp::Ordering::Equal;
                    }
                }
            }
            a.0.len().cmp(&b.0.len())
        });
        if let Some(e) = cmp_err {
            return Err(e);
        }
        groups = keyed;
    }
    // v0.10: HAVING is evaluated BEFORE windows (Postgres: windows see
    // only groups surviving HAVING). Collect surviving group indices.
    let mut surviving = Vec::with_capacity(groups.len());
    for (gi, (key_vals, idxs)) in groups.iter().enumerate() {
        let first: &[Value] = match idxs.first() {
            Some(&i) => &rows_eff[i].cells,
            None => &[],
        };
        let gscope = Scope {
            schema,
            row: first,
            prov: None,
        };
        let keep = match &stmt.having {
            None => true,
            Some(h) => eval_grouped_bool(
                q, outer, gscope, schema, rows_eff, idxs, key_vals, group_keys, h,
            )?,
        };
        if keep {
            surviving.push(gi);
        }
    }
    // v0.10: precompute window values over the surviving groups (one
    // input row per group).
    if !windows.is_empty() {
        let inputs = gather_window_inputs_grouped(
            q, outer, schema, rows_eff, &groups, &surviving, group_keys, windows,
        )?;
        install_windows(q, windows, &inputs, None)?;
    }
    // ORDER BY resolution needs the output schema + select-item positions;
    // the per-group fallback evaluates group-level expressions (aggregates
    // and GROUP BY columns, like Postgres) while all group context is alive.
    let out_qcols: Vec<QCol> = out_cols
        .iter()
        .map(|(n, ty)| QCol {
            qual: String::new(),
            name: n.clone(),
            ty: ty.clone(),

            hidden: false,
            src_ord: 0,
        })
        .collect();
    let item_pos = select_item_positions(stmt, schema);
    let mut out_rows = Vec::new();
    // v0.10: iterate surviving groups only (HAVING already applied).
    // `wctx.row` is the position in the surviving list, matching the
    // window input order.
    for (fgi, &gi) in surviving.iter().enumerate() {
        let (key_vals, idxs) = &groups[gi];
        // v0.10: point the window context at this group.
        if let Some(wctx) = q.wctx.as_mut() {
            wctx.row = fgi;
        }
        // Correlated subqueries inside the select list see the first row
        // of the group. Any correlated column must be group-bound for the
        // query to be valid, so every row in the group agrees on it.
        let (first, first_prov): (&[Value], Option<&[RowProv]>) = match idxs.first() {
            Some(&i) => (&rows_eff[i].cells, Some(&rows_eff[i].prov)),
            None => (&[], None),
        };
        let gscope = Scope {
            schema,
            row: first,
            prov: first_prov,
        };
        // v0.78: grouping-set NULL substitution. `null_items` holds the
        // select-item indices (and `usize::MAX - ci` for star columns)
        // whose bare columns are not in this grouping set: PG projects
        // them as NULL instead of raising 42803.
        let is_null_item = |key: usize| -> bool { null_items.is_some_and(|s| s.contains(&key)) };
        // v1.27: PG19 ProjectSet above the aggregate — an SRF call
        // anywhere in the target list (top-level or nested, e.g.
        // `generate_series(1,50)/10`) fans each grouped row out (the
        // plain path's `expand_srf`, v0.32), unless the SRF is a GROUP
        // BY key (v0.47 reads those from key_vals) or windows are
        // present (plain-path rule: windowed queries keep the scalar
        // reading).
        let expand_srf = windows.is_empty()
            && stmt.items.iter().enumerate().any(|(ii, item)| {
                if is_null_item(ii) {
                    return false;
                }
                match item {
                    SelectItem::Expr { expr, .. } => {
                        if group_keys.iter().any(|g| g == expr) {
                            return false;
                        }
                        let mut slots = Vec::new();
                        collect_target_srfs(q.eng, expr, group_keys, &mut slots);
                        !slots.is_empty()
                    }
                    _ => false,
                }
            });
        // Rows produced by this group: exactly one normally, or the SRF
        // fan-out (possibly zero rows when every SRF is empty). Each
        // fanned row carries its SRF bindings for ORDER BY terms that
        // name an SRF call textually (PG evaluates ORDER BY after the
        // ProjectSet).
        let group_rows: Vec<(Vec<Value>, Vec<(Expr, Value)>)> = if expand_srf {
            project_group_expanded(
                q,
                outer,
                stmt,
                schema,
                gscope,
                rows_eff,
                idxs,
                key_vals,
                group_keys,
                &is_null_item,
            )?
        } else {
            let mut cells = Vec::new();
            for (ii, item) in stmt.items.iter().enumerate() {
                cells.extend(grouped_project_item(
                    q,
                    outer,
                    gscope,
                    schema,
                    rows_eff,
                    idxs,
                    key_vals,
                    group_keys,
                    &is_null_item,
                    ii,
                    item,
                )?);
            }
            vec![(cells, Vec::new())]
        };
        for (cells, row_srf) in group_rows {
            q.srf_vals = row_srf;
            let sort_keys = if stmt.order_by.is_empty() {
                None
            } else {
                let mut fallback = |e: &Expr| {
                    eval_grouped(
                        q, outer, gscope, schema, rows_eff, idxs, key_vals, group_keys, e,
                    )
                };
                let mut keys = Vec::with_capacity(stmt.order_by.len());
                for term in &stmt.order_by {
                    keys.push(order_key(
                        stmt,
                        &out_qcols,
                        &item_pos,
                        &cells,
                        &term.expr,
                        &mut fallback,
                    )?);
                }
                Some(keys)
            };
            out_rows.push(OutRow {
                cells: Row::new(cells),
                prov: Vec::new(),
                full: None,
                sort_keys,
                // v0.10: ORDER BY terms with windows need the group index.
                // v1.27: no windows when expanding (see expand_srf above).
                win_idx: if windows.is_empty() { None } else { Some(gi) },
                // v1.28: grouped sort keys are precomputed above with the
                // row's SRF bindings live — nothing to rebind later.
                srf: Vec::new(),
            });
        }
        // v1.27: the fan-out bindings are per-row; never leak them past
        // the group's rows.
        q.srf_vals = Vec::new();
    }
    Ok(out_rows)
}

/// v1.27: project one select-list item for a grouped row, returning its
/// column values (stars expand to several). Shared by the scalar grouped
/// projection and by the SRF fan-out below (for the non-SRF items).
#[allow(clippy::too_many_arguments)]
pub(crate) fn grouped_project_item(
    q: &mut Q,
    outer: &[Scope],
    gscope: Scope,
    schema: &[QCol],
    rows_eff: &[QRow],
    idxs: &[usize],
    key_vals: &[Value],
    group_keys: &[Expr],
    is_null_item: &dyn Fn(usize) -> bool,
    ii: usize,
    item: &SelectItem,
) -> Result<Vec<Value>, ExecError> {
    let mut vals = Vec::new();
    match item {
        SelectItem::All => {
            // v0.23: hidden columns are skipped by `*`.
            for (ci, c) in schema.iter().enumerate().filter(|(_, c)| !c.hidden) {
                if is_null_item(usize::MAX - ci) {
                    vals.push(Value::Null);
                } else {
                    vals.push(grouped_col_value(
                        gscope,
                        group_keys,
                        key_vals,
                        c.qual.as_str(),
                        &c.name,
                    )?);
                }
            }
        }
        SelectItem::AllOf(qual) => {
            // v0.23: expand in the qualifier's source-column order.
            let idx = qual_star_order(schema, qual);
            if idx.is_empty() {
                return Err(exec_err(
                    "42P01",
                    format!("missing FROM-clause entry for table \"{}\"", qual),
                ));
            }
            for i in idx {
                let c = &schema[i];
                if is_null_item(usize::MAX - i) {
                    vals.push(Value::Null);
                } else {
                    vals.push(grouped_col_value(
                        gscope,
                        group_keys,
                        key_vals,
                        qual.as_str(),
                        &c.name,
                    )?);
                }
            }
        }
        SelectItem::CompositeStar(expr) => {
            // v2.35: splice the composite value's fields (NULL
            // composite -> one NULL per field).
            let refs: Vec<&[QCol]> = vec![schema];
            let fields = super::describe::composite_star_fields(
                q.eng, q.snap, q.own, q.session, &refs, expr,
            )
            .ok_or_else(|| {
                exec_err(
                    "42804",
                    "column notation .star applied to a non-composite type".to_string(),
                )
            })?;
            if is_null_item(ii) {
                for _ in &fields {
                    vals.push(Value::Null);
                }
            } else {
                let v = eval_grouped(
                    q, outer, gscope, schema, rows_eff, idxs, key_vals, group_keys, expr,
                )?;
                match v {
                    Value::Record(cells) => vals.extend(cells.into_iter().map(|(_, v)| v)),
                    Value::Null => {
                        for _ in &fields {
                            vals.push(Value::Null);
                        }
                    }
                    other => {
                        return Err(exec_err(
                            "42804",
                            format!(
                                "column notation .star applied to type {}, which is not a composite type",
                                other.type_name()
                            ),
                        ));
                    }
                }
            }
        }
        SelectItem::Expr { expr, .. } => {
            if is_null_item(ii) {
                vals.push(Value::Null);
            } else {
                vals.push(eval_grouped(
                    q, outer, gscope, schema, rows_eff, idxs, key_vals, group_keys, expr,
                )?);
            }
        }
    }
    Ok(vals)
}

/// v1.27: one SRF occurrence collected from a select item — PG19's
/// ProjectSet target-list scan finds SRF calls nested anywhere in the
/// target list (not just top-level), e.g. `generate_series(1,50)/10`.
/// Each textual occurrence fans out separately; the fan-out zips them
/// with NULL padding. Shared by the grouped path (ProjectSet over Agg)
/// and, since v1.28, the plain path (ProjectSet over the scan).
pub(crate) struct SrfSlot {
    pub(crate) name: String,
    pub(crate) args: Vec<Expr>,
    /// The exact call expression; `eval_grouped`/`eval_expr` match it
    /// structurally against `q.srf_vals`.
    pub(crate) call: Expr,
}

/// v1.27: collect the SRF calls to fan out for one select item. Skips:
/// an SRF call that is itself a GROUP BY key (v0.47 reads those from
/// key_vals), SRFs under aggregate/window calls (those keep the existing
/// below-Agg evaluation path), and SRFs inside subqueries (their own
/// query level handles them, with a fresh Q). v1.28: shared with the
/// plain path, which passes empty group keys.
pub(crate) fn collect_target_srfs(
    eng: &Engine,
    e: &Expr,
    group_keys: &[Expr],
    out: &mut Vec<SrfSlot>,
) {
    match e {
        // Pruned: aggregates and windows keep their existing
        // evaluation paths; subqueries are their own query level.
        // v1.30: ordered-set aggregates prune like plain aggregates.
        Expr::Agg { .. } | Expr::WithinGroup { .. } | Expr::Window { .. } => {}
        Expr::ScalarSub(_)
        | Expr::JsonArraySubq { .. }
        | Expr::ArraySubquery(_)
        | Expr::InSub { .. }
        | Expr::Quantified { .. }
        | Expr::Exists { .. } => {}
        // v2.47: WHERE CURRENT OF is a leaf for SRF collection.
        Expr::CurrentOf(_) => {}
        Expr::Func { name, args } if is_srf(eng, name) => {
            if !group_keys.iter().any(|g| g == e) {
                out.push(SrfSlot {
                    name: name.clone(),
                    args: args.clone(),
                    call: e.clone(),
                });
            }
            // Pruned: no SRF collection inside SRF arguments.
        }
        Expr::NamedArg { expr, .. } => collect_target_srfs(eng, expr, group_keys, out),
        // v2.21: collation wrappers are transparent to SRF collection.
        Expr::Collate { expr, .. } | Expr::CollationFor { expr } => {
            collect_target_srfs(eng, expr, group_keys, out)
        }
        Expr::Column { .. }
        | Expr::ResolvedCol { .. }
        | Expr::Literal(_)
        | Expr::Param(_)
        | Expr::WholeRow { .. } => {}
        Expr::Arith { left, right, .. }
        | Expr::Concat(left, right)
        | Expr::JsonOp { left, right, .. }
        | Expr::Cmp { left, right, .. }
        | Expr::And(left, right)
        | Expr::Or(left, right)
        | Expr::IsDistinctFrom { left, right, .. } => {
            collect_target_srfs(eng, left, group_keys, out);
            collect_target_srfs(eng, right, group_keys, out);
        }
        Expr::Cast { expr, .. }
        | Expr::CastNamed { expr, .. }
        | Expr::FieldAccess { expr, .. }
        | Expr::Not(expr)
        | Expr::BitNot(expr)
        | Expr::Neg(expr)
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Extract { from: expr, .. } => collect_target_srfs(eng, expr, group_keys, out),
        // v1.86: AT TIME ZONE.
        Expr::AtTimeZone { expr, zone } => {
            collect_target_srfs(eng, expr, group_keys, out);
            if let Some(z) = zone {
                collect_target_srfs(eng, z, group_keys, out);
            }
        }
        Expr::Row(elems) => {
            for el in elems {
                collect_target_srfs(eng, el, group_keys, out);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_target_srfs(eng, expr, group_keys, out);
            collect_target_srfs(eng, pattern, group_keys, out);
            if let Some(esc) = escape {
                collect_target_srfs(eng, esc, group_keys, out);
            }
        }
        Expr::Regex { expr, pattern, .. } => {
            collect_target_srfs(eng, expr, group_keys, out);
            collect_target_srfs(eng, pattern, group_keys, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_target_srfs(eng, expr, group_keys, out);
            collect_target_srfs(eng, low, group_keys, out);
            collect_target_srfs(eng, high, group_keys, out);
        }
        Expr::Func { args, .. } => {
            for a in args {
                collect_target_srfs(eng, a, group_keys, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            else_,
            ..
        } => {
            if let Some(o) = operand {
                collect_target_srfs(eng, o, group_keys, out);
            }
            for (k, r) in whens {
                collect_target_srfs(eng, k, group_keys, out);
                collect_target_srfs(eng, r, group_keys, out);
            }
            if let Some(el) = else_ {
                collect_target_srfs(eng, el, group_keys, out);
            }
        }
        Expr::ArrayCtor { elems, .. } => {
            for el in elems {
                collect_target_srfs(eng, el, group_keys, out);
            }
        }
        Expr::Subscript { array, indices, .. } => {
            collect_target_srfs(eng, array, group_keys, out);
            for i in indices {
                collect_target_srfs(eng, i, group_keys, out);
            }
        }
        Expr::Slice { array, bounds, .. } => {
            collect_target_srfs(eng, array, group_keys, out);
            for (lo, hi) in bounds {
                if let Some(b) = lo {
                    collect_target_srfs(eng, b, group_keys, out);
                }
                if let Some(b) = hi {
                    collect_target_srfs(eng, b, group_keys, out);
                }
            }
        }
        Expr::UserOp { left, right, .. } => {
            collect_target_srfs(eng, left, group_keys, out);
            collect_target_srfs(eng, right, group_keys, out);
        }
    }
}

/// v1.27: PG19 ProjectSet above the aggregate (`nodeProjectSet.c`
/// `ExecProjectSRF`). Each grouped row fans out to one output row per
/// SRF element; several SRFs zip with NULL padding for the exhausted
/// ones; an all-empty SRF set drops the grouped row (`hasresult`
/// false). SRF calls are found nested anywhere in the target list
/// (PG19's target-list SRF scan): each select item is evaluated per
/// fanned row with its SRF calls bound to that row's values
/// (`q.srf_vals`, intercepted in `eval_grouped`'s `Expr::Func` arm).
/// SRF arguments evaluate once per group in grouped context
/// (aggregates fold the group, bare columns must be group-bound).
/// Returns the output rows with each row's SRF bindings (the caller
/// rebinds them for ORDER BY terms that name an SRF call textually —
/// PG evaluates ORDER BY after the ProjectSet).
#[allow(clippy::too_many_arguments)]
pub(crate) fn project_group_expanded(
    q: &mut Q,
    outer: &[Scope],
    stmt: &SelectStmt,
    schema: &[QCol],
    gscope: Scope,
    rows_eff: &[QRow],
    idxs: &[usize],
    key_vals: &[Value],
    group_keys: &[Expr],
    is_null_item: &dyn Fn(usize) -> bool,
) -> Result<Vec<(Vec<Value>, Vec<(Expr, Value)>)>, ExecError> {
    let saved_srf = std::mem::take(&mut q.srf_vals);
    // Collect the SRF fan-out slots across the select items. A whole
    // item that is a GROUP BY key (or a grouping-set NULL item) is not
    // scanned: it reads from key_vals / NULL like a plain column.
    let mut slots: Vec<SrfSlot> = Vec::new();
    for (ii, item) in stmt.items.iter().enumerate() {
        if let SelectItem::Expr { expr, .. } = item {
            if !is_null_item(ii) && !group_keys.iter().any(|g| g == expr) {
                collect_target_srfs(q.eng, expr, group_keys, &mut slots);
            }
        }
    }
    // SRF arguments evaluate once per group, in grouped context; the
    // SRF then runs on those values (this is what the old 42883 arm in
    // `eval_grouped` refused to do).
    let mut fans: Vec<Vec<Value>> = Vec::with_capacity(slots.len());
    for slot in &slots {
        // v2.66: grouping-sets mode — an SRF call that is a grouping
        // expression of the level but not of the current set yields a
        // single NULL for this set (no fan-out, arguments unevaluated).
        if let Some(union) = &q.grouping_union {
            if union.iter().any(|u| u == &slot.call) {
                fans.push(vec![Value::Null]);
                continue;
            }
        }
        let mut avals = Vec::with_capacity(slot.args.len());
        for a in &slot.args {
            avals.push(eval_grouped(
                q, outer, gscope, schema, rows_eff, idxs, key_vals, group_keys, a,
            )?);
        }
        fans.push(if is_builtin_srf(&slot.name) {
            eval_srf_vals(q, &slot.name, &avals, &slot.args)?
        } else {
            let mut chained: Vec<Scope> = outer.to_vec();
            chained.push(gscope);
            eval_user_srf_vals(q, &chained, &slot.name, &avals)?
        });
    }
    // The fan-out width comes from the SRF columns only — a row is
    // produced only when at least one SRF yields a value. Plain columns
    // repeat and never create rows on their own.
    let width = fans.iter().map(Vec::len).max().unwrap_or(0);
    let mut rows = Vec::with_capacity(width);
    for k in 0..width {
        // Bind this row's SRF values (NULL-padded past exhaustion).
        q.srf_vals = slots
            .iter()
            .zip(&fans)
            .map(|(s, fan)| (s.call.clone(), fan.get(k).cloned().unwrap_or(Value::Null)))
            .collect();
        let mut cells = Vec::new();
        for (ii, item) in stmt.items.iter().enumerate() {
            cells.extend(grouped_project_item(
                q,
                outer,
                gscope,
                schema,
                rows_eff,
                idxs,
                key_vals,
                group_keys,
                is_null_item,
                ii,
                item,
            )?);
        }
        rows.push((cells, q.srf_vals.clone()));
    }
    q.srf_vals = saved_srf;
    Ok(rows)
}

/// A bare column in a grouped query: it must be group-bound — either one
/// of the GROUP BY expressions (same column, or structurally identical)
/// — else 42803, like Postgres.
pub(crate) fn grouped_col_value(
    gscope: Scope,
    group_by: &[Expr],
    key_vals: &[Value],
    qual: &str,
    name: &str,
) -> Result<Value, ExecError> {
    let qual_opt = if qual.is_empty() { None } else { Some(qual) };
    let (rsi, rci) = resolve_col(&[gscope], qual_opt, name)?;
    for (i, g) in group_by.iter().enumerate() {
        match g {
            Expr::Column {
                table: gq,
                name: gn,
            } => {
                if let Ok((gsi, gci)) = resolve_col(&[gscope], gq.as_deref(), gn) {
                    if gsi == rsi && gci == rci {
                        return Ok(key_vals[i].clone());
                    }
                }
            }
            _ => {
                let probe = Expr::Column {
                    table: qual_opt.map(|s| s.to_string()),
                    name: name.to_string(),
                };
                if *g == probe {
                    return Ok(key_vals[i].clone());
                }
            }
        }
    }
    Err(exec_err(
        "42803",
        format!(
            "column \"{}\" must appear in the GROUP BY clause or be used in an aggregate function",
            name
        ),
    ))
}

/// Evaluate a select-list / HAVING expression for one group: aggregates
/// fold the group's rows, bare columns must be group-bound, and
/// subqueries evaluate with the group's first row as correlation scope.
/// v2.41: resolve a user-defined aggregate by (possibly qualified)
/// name. The registry is name-keyed; a same-name aggregate with
/// different argument types lives under a `name\u{1}sig` composite
/// key and is found by the prefix scan.
pub(crate) fn find_user_agg(
    db: &crate::storage::Database,
    name: &str,
) -> Option<crate::storage::AggDef> {
    let base = name.rsplit('.').next().unwrap_or(name);
    if let Some(d) = db.aggregates.get(name).or_else(|| db.aggregates.get(base)) {
        return Some(d.clone());
    }
    let prefix = format!("{}\u{1}", base);
    db.aggregates
        .iter()
        .find(|(k, _)| k.starts_with(&prefix))
        .map(|(_, d)| d.clone())
}

/// v2.41: evaluate a user-defined ordered-set aggregate call (the
/// parser's `__within_group` marker). The definition must be an
/// ordered-set aggregate built on PG's ordered_set_transition
/// machinery; the final function selects the ordered-set kind.
pub(crate) fn eval_user_within_group(
    q: &mut Q,
    outer: &[Scope],
    gscope: Scope,
    schema: &[QCol],
    rows: &[QRow],
    idxs: &[usize],
    marker_args: &[Expr],
) -> Result<Value, ExecError> {
    // args[0] = the call (possibly FILTER-wrapped); args[1..] = the
    // WITHIN GROUP sort keys with direction wrappers.
    let (inner, filter) = match &marker_args[0] {
        Expr::Func { name, args } if name == "__agg_filter" => (&args[0], Some(&args[1])),
        other => (other, None),
    };
    let (iname, iargs) = match inner {
        Expr::Func { name, args } => (name, args),
        _ => {
            return Err(exec_err(
                "42809",
                "WITHIN GROUP specified, but the call is not an aggregate function".to_string(),
            ));
        }
    };
    let def = find_user_agg(&q.eng.db, iname);
    let def = match def {
        Some(d) if d.ordered_set => d,
        _ => {
            return Err(exec_err(
                "42809",
                format!(
                    "WITHIN GROUP specified, but {} is not an ordered-set aggregate",
                    iname
                ),
            ));
        }
    };
    let sfunc_base = def.sfunc.rsplit('.').next().unwrap_or(&def.sfunc);
    if sfunc_base != "ordered_set_transition" && sfunc_base != "ordered_set_transition_multi" {
        return Err(exec_err(
            "42809",
            format!(
                "WITHIN GROUP specified, but {} is not an ordered-set aggregate",
                iname
            ),
        ));
    }
    let ff = def
        .finalfunc
        .as_deref()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    // PG19: rank_final is the hypothetical-set final function; the
    // definition must carry the HYPOTHETICAL flag.
    if ff == "rank_final" && !def.hypothetical {
        return Err(exec_err(
            "42809",
            format!(
                "WITHIN GROUP specified, but {} is not a hypothetical-set aggregate",
                iname
            ),
        ));
    }
    let kind = match ff.as_str() {
        "percentile_disc_final" => crate::sql::OrderedSetAgg::PercentileDisc,
        "percentile_cont_final" => crate::sql::OrderedSetAgg::PercentileCont,
        "rank_final" => crate::sql::OrderedSetAgg::Rank,
        _ => {
            return Err(exec_err(
                "42883",
                format!("function {}() does not exist", ff),
            ));
        }
    };
    let mut terms: Vec<crate::sql::OrderTerm> = Vec::new();
    for k in &marker_args[1..] {
        let mut e = k;
        let mut desc = false;
        let mut nulls_first: Option<bool> = None;
        loop {
            match e {
                Expr::Func { name, args } if name == "__wg_desc" => {
                    desc = true;
                    e = &args[0];
                }
                Expr::Func { name, args } if name == "__wg_nf" => {
                    nulls_first = Some(true);
                    e = &args[0];
                }
                Expr::Func { name, args } if name == "__wg_nl" => {
                    nulls_first = Some(false);
                    e = &args[0];
                }
                _ => break,
            }
        }
        terms.push(crate::sql::OrderTerm {
            expr: e.clone(),
            desc,
            nulls_first,
        });
    }
    eval_within_group_agg(
        q, outer, gscope, schema, rows, idxs, kind, iargs, &terms, filter,
    )
}

/// v2.41: sort a group's row indices by an aggregate ORDER BY key
/// list (the parser's `__agg_order` marker keys). Plain keys compare
/// with the window comparator (direction + NULL placement); USING
/// keys evaluate the named operator pairwise (it is the opclass's
/// less-than function: a ~<~ b orders a first).
pub(crate) fn sort_idxs_by_agg_order(
    q: &mut Q,
    outer: &[Scope],
    schema: &[QCol],
    rows: &[QRow],
    idxs: &[usize],
    key_exprs: &[Expr],
) -> Result<Vec<usize>, ExecError> {
    // Unwrap the key wrappers into (expr, desc, nulls_first, using).
    struct Key {
        expr: Expr,
        desc: bool,
        nulls_first: Option<bool>,
        using: Option<String>,
    }
    let mut keys: Vec<Key> = Vec::new();
    for k in key_exprs {
        let mut e = k;
        let mut desc = false;
        let mut nulls_first: Option<bool> = None;
        let mut using: Option<String> = None;
        loop {
            match e {
                Expr::Func { name, args } if name == "__wg_desc" => {
                    desc = true;
                    e = &args[0];
                }
                Expr::Func { name, args } if name == "__wg_nf" => {
                    nulls_first = Some(true);
                    e = &args[0];
                }
                Expr::Func { name, args } if name == "__wg_nl" => {
                    nulls_first = Some(false);
                    e = &args[0];
                }
                Expr::Func { name, args } if name == "__agg_using" => {
                    if let Expr::Literal(crate::sql::Literal::Text(op)) = &args[1] {
                        using = Some(op.to_string());
                    }
                    e = &args[0];
                }
                _ => break,
            }
        }
        keys.push(Key {
            expr: e.clone(),
            desc,
            nulls_first,
            using,
        });
    }
    // Evaluate the plain keys per row once.
    let mut plain_vals: Vec<Vec<Value>> = Vec::with_capacity(idxs.len());
    for &i in idxs {
        let frame = Scope {
            schema,
            row: &rows[i].cells,
            prov: None,
        };
        let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
        buf.extend_from_slice(outer);
        buf.push(frame);
        let mut vals = Vec::with_capacity(keys.len());
        for k in &keys {
            vals.push(eval_expr(q, &buf, &k.expr)?);
        }
        plain_vals.push(vals);
    }
    let pos_of: std::collections::HashMap<usize, usize> =
        idxs.iter().enumerate().map(|(p, &i)| (i, p)).collect();
    let mut order: Vec<usize> = idxs.to_vec();
    let mut sort_err: Option<ExecError> = None;
    order.sort_by(|&a, &b| {
        if sort_err.is_some() {
            return Ordering::Equal;
        }
        let (pa, pb) = (pos_of[&a], pos_of[&b]);
        for (ki, k) in keys.iter().enumerate() {
            let (av, bv) = (&plain_vals[pa][ki], &plain_vals[pb][ki]);
            let ord = if let Some(op) = &k.using {
                // NULL keys: the operator is strict, so a NULL on
                // either side is "not less" both ways — fall back to
                // the default NULL placement for ASC.
                if *av == Value::Null || *bv == Value::Null {
                    match compare_values(av, bv, false, None) {
                        Ok(o) => o,
                        Err(e) => {
                            sort_err = Some(e);
                            return Ordering::Equal;
                        }
                    }
                } else {
                    let lt = Expr::UserOp {
                        op: op.clone(),
                        left: Box::new(value_literal_expr(av)),
                        right: Box::new(value_literal_expr(bv)),
                    };
                    let gt = Expr::UserOp {
                        op: op.clone(),
                        left: Box::new(value_literal_expr(bv)),
                        right: Box::new(value_literal_expr(av)),
                    };
                    match (eval_expr(q, &[], &lt), eval_expr(q, &[], &gt)) {
                        (Ok(Value::Bool(true)), _) => Ordering::Less,
                        (_, Ok(Value::Bool(true))) => Ordering::Greater,
                        (Ok(_), Ok(_)) => Ordering::Equal,
                        (Err(e), _) | (_, Err(e)) => {
                            sort_err = Some(e);
                            return Ordering::Equal;
                        }
                    }
                }
            } else {
                match compare_values(av, bv, k.desc, k.nulls_first) {
                    Ok(o) => o,
                    Err(e) => {
                        sort_err = Some(e);
                        return Ordering::Equal;
                    }
                }
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    });
    if let Some(e) = sort_err {
        return Err(e);
    }
    Ok(order)
}

pub(crate) fn eval_grouped(
    q: &mut Q,
    outer: &[Scope],
    gscope: Scope,
    schema: &[QCol],
    rows: &[QRow],
    idxs: &[usize],
    key_vals: &[Value],
    group_by: &[Expr],
    e: &Expr,
) -> Result<Value, ExecError> {
    // v0.80: `GROUPING(...)` — PG19's grouping-set mask. The i-th
    // argument (left to right) contributes bit (n-1-i): 1 when the
    // argument is absent from the current grouping set, 0 when it is
    // present. Arguments were validated against the union of all sets in
    // `exec_agg`, so only the current set matters here.
    // v1.96: user-defined aggregates (CREATE AGGREGATE) parse as
    // plain function calls; fold them here in grouped evaluation.
    // v2.41: DISTINCT / FILTER markers around a possible user
    // aggregate (parser cannot see the catalog). Unwrap them here;
    // a marker around anything that is not a user aggregate is
    // PG19 parse_func.c's 42803.
    // v2.41: peel combined marker layers (ORDER BY inside DISTINCT
    // inside FILTER, as the parser nests them) around a possible
    // user aggregate and fold it in one place.
    {
        let mut core = e;
        let mut distinct = false;
        let mut filter: Option<&Expr> = None;
        let mut order_keys: Option<&[Expr]> = None;
        let mut peeled = false;
        loop {
            match core {
                Expr::Func { name, args } if name == "__agg_distinct" => {
                    distinct = true;
                    core = &args[0];
                    peeled = true;
                }
                Expr::Func { name, args } if name == "__agg_filter" => {
                    filter = Some(&args[1]);
                    core = &args[0];
                    peeled = true;
                }
                Expr::Func { name, args } if name == "__agg_order" => {
                    order_keys = Some(&args[1..]);
                    core = &args[0];
                    peeled = true;
                }
                _ => break,
            }
        }
        if peeled {
            let sorted_holder: Option<Vec<usize>> = match order_keys {
                Some(keys) => Some(sort_idxs_by_agg_order(q, outer, schema, rows, idxs, keys)?),
                None => None,
            };
            let use_idxs: &[usize] = sorted_holder.as_deref().unwrap_or(idxs);
            if let Expr::Func {
                name: cname,
                args: cargs,
            } = core
            {
                if find_user_agg(&q.eng.db, cname).is_some() {
                    return eval_user_agg(
                        q, outer, schema, rows, use_idxs, cname, cargs, distinct, filter,
                    );
                }
            }
        }
    }
    if let Expr::Func { name, args } = e {
        if name == "__agg_order" {
            // v2.41: aggregate ORDER BY on a possible user aggregate:
            // sort the group's rows by the keys, then evaluate the
            // wrapped call (which may itself carry DISTINCT/FILTER
            // markers) over the sorted indices.
            let mut probe = &args[0];
            loop {
                match probe {
                    Expr::Func { name: n, args: a }
                        if n == "__agg_distinct" || n == "__agg_filter" =>
                    {
                        probe = &a[0];
                    }
                    _ => break,
                }
            }
            let is_user_agg = matches!(probe, Expr::Func { name: n, .. }
                if find_user_agg(&q.eng.db, n).is_some());
            if is_user_agg {
                let sorted = sort_idxs_by_agg_order(q, outer, schema, rows, idxs, &args[1..])?;
                return eval_grouped(
                    q, outer, gscope, schema, rows, &sorted, key_vals, group_by, &args[0],
                );
            }
            let iname = if let Expr::Func { name: n, .. } = probe {
                n.clone()
            } else {
                "?".to_string()
            };
            return Err(exec_err(
                "42883",
                format!("function {}() does not exist", iname),
            ));
        }
        if name == "__agg_distinct" || name == "__agg_filter" {
            let (inner, filter) = if name == "__agg_filter" {
                (&args[0], Some(&args[1]))
            } else {
                (&args[0], None)
            };
            if let Expr::Func {
                name: iname,
                args: iargs,
            } = inner
            {
                let base = iname.rsplit('.').next().unwrap_or(iname);
                if q.eng.db.aggregates.contains_key(iname) || q.eng.db.aggregates.contains_key(base)
                {
                    return eval_user_agg(
                        q,
                        outer,
                        schema,
                        rows,
                        idxs,
                        iname,
                        iargs,
                        name == "__agg_distinct",
                        filter,
                    );
                }
            }
            let what = if name == "__agg_distinct" {
                "DISTINCT"
            } else {
                "FILTER"
            };
            let iname = if let Expr::Func { name: n, .. } = inner {
                n.clone()
            } else {
                "?".to_string()
            };
            return Err(exec_err(
                "42803",
                format!(
                    "{} specified, but {} is not an aggregate function",
                    what, iname
                ),
            ));
        }
    }
    if let Expr::Func { name, args } = e {
        if name == "__within_group" {
            return eval_user_within_group(q, outer, gscope, schema, rows, idxs, args);
        }
    }
    if let Expr::Func { name, args } = e {
        let base = name.rsplit('.').next().unwrap_or(name);
        if q.eng.db.aggregates.contains_key(name)
            || q.eng.db.aggregates.contains_key(base)
            || find_user_agg(&q.eng.db, name).is_some()
        {
            return eval_user_agg(q, outer, schema, rows, idxs, name, args, false, None);
        }
    }
    if let Expr::Func { name, args } = e {
        if name == "grouping" {
            // v2.66: a call whose arguments are not grouping
            // expressions of THIS level may belong to an enclosing
            // level (GROUPING() inside a subquery) — delegate to the
            // installed grouping frame when it validates there.
            let local = args
                .iter()
                .all(|a| group_by.iter().any(|k| grouping_arg_matches(schema, a, k)));
            if !local {
                // Search the frame stack innermost-first for the
                // level whose union validates every argument.
                for (cur_keys, _, union, fschema) in q.grouping_frame.iter().rev() {
                    if args
                        .iter()
                        .all(|a| union.iter().any(|k| grouping_arg_matches(fschema, a, k)))
                    {
                        let n = args.len();
                        let mut mask: i64 = 0;
                        for (i, a) in args.iter().enumerate() {
                            if !cur_keys.iter().any(|k| grouping_arg_matches(fschema, a, k)) {
                                mask |= 1i64 << (n - 1 - i);
                            }
                        }
                        return Ok(Value::Int(mask));
                    }
                }
            }
            let n = args.len();
            let mut mask: i64 = 0;
            for (i, a) in args.iter().enumerate() {
                if !group_by.iter().any(|k| grouping_arg_matches(schema, a, k)) {
                    mask |= 1i64 << (n - 1 - i);
                }
            }
            return Ok(Value::Int(mask));
        }
    }
    // v0.95: PG19 parse_agg.c — check whole-expression structural
    // equality against GROUP BY before descending into the expression.
    // `SELECT lower(c) ... GROUP BY lower(c)` is legal; without this the
    // evaluator descends into `lower(c)` and rejects the bare `c` with
    // 42803.
    for (i, g) in group_by.iter().enumerate() {
        if e == g {
            return Ok(key_vals[i].clone());
        }
    }
    // v2.66: grouping-sets mode — an expression that is a grouping
    // expression of this query LEVEL but not of the current set
    // evaluates to NULL for this set (PG19 grouping-set semantics;
    // applies to select list, HAVING, ORDER BY, window arguments).
    if let Some(union) = &q.grouping_union {
        if union.iter().any(|u| u == e) {
            return Ok(Value::Null);
        }
    }
    match e {
        // v0.95: a NamedArg that reaches evaluation unwraps to its value
        // (function-call paths resolve named args first).
        Expr::NamedArg { expr, .. } => eval_grouped(
            q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
        ),
        // v2.47: WHERE CURRENT OF never reaches grouped evaluation.
        Expr::CurrentOf(_) => Err(exec_err(
            "0A000",
            "WHERE CURRENT OF is only valid as the WHERE clause of UPDATE or DELETE".to_string(),
        )),
        // v2.21: COLLATE evaluates its operand (the derivation rules
        // were enforced by the statement pre-pass); COLLATION FOR
        // yields the operand's collation name.
        Expr::Collate { expr, .. } => eval_grouped(
            q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
        ),
        Expr::CollationFor { expr } => {
            crate::exec::collate::eval_collation_for(q, std::slice::from_ref(&gscope), expr)
        }
        Expr::Agg {
            func,
            arg,
            distinct,
            arg2,
            agg_order_by,
            filter,
            ..
        } => eval_agg_func(
            q,
            outer,
            schema,
            rows,
            idxs,
            *func,
            arg.as_deref(),
            *distinct,
            arg2.as_deref(),
            agg_order_by,
            filter.as_deref(),
        ),
        // v1.30: PG19 ordered-set aggregate (WITHIN GROUP).
        Expr::WithinGroup {
            func,
            direct_args,
            within_order_by,
            filter,
        } => eval_within_group_agg(
            q,
            outer,
            gscope,
            schema,
            rows,
            idxs,
            *func,
            direct_args,
            within_order_by,
            filter.as_deref(),
        ),
        Expr::Column { table, name } => {
            let qual = table.as_deref().unwrap_or("");
            // v0.73: PG19 whole-row fallback for a bare range name (see
            // eval_expr); evaluates against the group's first row.
            if qual.is_empty()
                && matches!(
                    resolve_col(&[gscope], None, name),
                    Err(ref e) if e.code == "42703"
                )
                && gscope.schema.iter().any(|c| c.qual == *name)
            {
                let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                scopes.extend_from_slice(outer);
                scopes.push(gscope);
                return eval_wholerow(&scopes, name);
            }
            // v1.13: `tableoid` in grouped evaluation — resolve from the
            // group's first row provenance (the key was computed per-row).
            if name == "tableoid"
                && matches!(
                    resolve_col(&[gscope], table.as_deref(), name),
                    Err(ref e) if e.code == "42703"
                )
            {
                let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                scopes.extend_from_slice(outer);
                scopes.push(gscope);
                // If tableoid is a GROUP BY key, use the computed key value.
                for (i, g) in group_by.iter().enumerate() {
                    if *g
                        == (Expr::Column {
                            table: table.clone(),
                            name: name.clone(),
                        })
                    {
                        return Ok(key_vals[i].clone());
                    }
                }
                return eval_tableoid(q, &scopes, table.as_deref());
            }
            // v1.17: `xmin`/`xmax` in grouped evaluation — resolve from
            // the group's first row provenance, like `tableoid`.
            if (name == "xmin" || name == "xmax")
                && matches!(
                    resolve_col(&[gscope], table.as_deref(), name),
                    Err(ref e) if e.code == "42703"
                )
            {
                let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                scopes.extend_from_slice(outer);
                scopes.push(gscope);
                // If xmin/xmax is a GROUP BY key, use the computed key value.
                for (i, g) in group_by.iter().enumerate() {
                    if *g
                        == (Expr::Column {
                            table: table.clone(),
                            name: name.clone(),
                        })
                    {
                        return Ok(key_vals[i].clone());
                    }
                }
                return eval_xmin_xmax(q, &scopes, table.as_deref(), name);
            }
            // v2.64: a column that does not exist at this query level at
            // all may be a correlated reference to an enclosing level —
            // PG19 allows outer references in aggregate subqueries, e.g.
            // `(select (t.f1)::int, count(*) from int4_tbl)` or a whole-row
            // `(j is null)` beside count(*). Group-bound checking (42803)
            // only applies to this level's own columns; resolve against
            // the outer scopes first when this level has no such column.
            if matches!(
                resolve_col(&[gscope], table.as_deref(), name),
                Err(ref e) if e.code == "42703"
            ) {
                if table.is_none()
                    && outer
                        .iter()
                        .any(|sc| sc.schema.iter().any(|c| c.qual == *name))
                {
                    let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                    scopes.extend_from_slice(outer);
                    scopes.push(gscope);
                    return eval_wholerow(&scopes, name);
                }
                if resolve_col(outer, table.as_deref(), name).is_ok() {
                    return eval_expr(q, outer, e);
                }
            }
            // v2.66: functional dependency — if this column's table
            // PRIMARY KEY is group-bound in the current set, the
            // column is group-constant: read it from the group's
            // first row (PG19 parse_agg FD rule).
            if fd_bound_in_set(q, schema, group_by, qual, name) {
                let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                scopes.extend_from_slice(outer);
                scopes.push(gscope);
                return eval_expr(q, &scopes, e);
            }
            // v2.66: grouping-sets mode — a bare column that is a
            // grouping key of the LEVEL but not of the current set
            // yields NULL for this set, not 42803.
            if let Some(union) = &q.grouping_union {
                if union.iter().any(|k| grouping_arg_matches(schema, e, k)) {
                    return Ok(Value::Null);
                }
            }
            grouped_col_value(gscope, group_by, key_vals, qual, name)
        }
        // v0.73: whole-row refs evaluate against the group's first row,
        // like correlated subqueries do here.
        Expr::WholeRow { qual } => {
            let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            scopes.extend_from_slice(outer);
            scopes.push(gscope);
            eval_wholerow(&scopes, qual)
        }
        // Resolved columns never reach grouped evaluation (GROUP BY /
        // select-list expressions are resolved per row at runtime).
        Expr::ResolvedCol { .. } => Err(exec_err(
            "XX000",
            "internal error: resolved column in grouped evaluation",
        )),
        // Subqueries are their own query level: evaluate normally, with
        // the group's first row available for correlation.
        // v1.22: `IN (subquery)` / quantified comparisons may hold
        // aggregates in the left side at THIS level (e.g.
        // `(1 = ANY(array_agg(f1))) = ANY (SELECT ...)`); PG computes
        // them with the group and the SubPlan references the value, so
        // evaluate the left side in grouped context first.
        Expr::InSub { expr, sub, neg } if contains_agg(expr) => {
            let lv = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            scopes.extend_from_slice(outer);
            scopes.push(gscope);
            eval_in_value(q, &scopes, lv, sub, *neg)
        }
        Expr::Quantified {
            left,
            op,
            quant,
            sub,
        } if contains_agg(left) => {
            let lv = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, left,
            )?;
            let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            scopes.extend_from_slice(outer);
            scopes.push(gscope);
            eval_quantified_value(q, &scopes, lv, op, *quant, sub)
        }
        Expr::ScalarSub(_)
        | Expr::JsonArraySubq { .. }
        | Expr::ArraySubquery(_)
        | Expr::InSub { .. }
        | Expr::Quantified { .. }
        | Expr::UserOp { .. }
        | Expr::Exists { .. } => {
            let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            scopes.extend_from_slice(outer);
            scopes.push(gscope);
            // v2.66: GROUPING() inside the subquery resolves against
            // THIS level's grouping sets — install the frame for the
            // scalar evaluation path.
            let union = q
                .grouping_union
                .clone()
                .unwrap_or_else(|| group_by.to_vec());
            q.grouping_frame
                .push((group_by.to_vec(), key_vals.to_vec(), union, schema.to_vec()));
            let r = eval_expr(q, &scopes, e);
            q.grouping_frame.pop();
            r
        }
        Expr::Literal(lit) => Ok(lit.clone().into_value()),
        Expr::Param(n) => Err(exec_err("42P02", format!("there is no parameter ${}", n))),
        Expr::Arith { op, left, right } => {
            let va = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, left,
            )?;
            let vb = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, right,
            )?;
            eval_arith(*op, &va, &vb)
        }
        Expr::Cast { expr, to, .. } => {
            if let Some(v) = cast_empty_array_ctor(expr, to) {
                return Ok(v);
            }
            let v = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            // v2.62: catalog-dependent casts (regclass & friends)
            // need the catalog, exactly like eval_expr's Cast arm —
            // the context-free eval_cast 42846s them, which broke
            // e.g. GROUP BY starelid with starelid::regclass in the
            // select list.
            match to {
                ColType::Regclass => return eval_regclass_cast(q, &v),
                ColType::Regproc => return eval_regproc_cast(q, &v),
                ColType::Regprocedure => {
                    return eval_cast_named(q, &v, "regprocedure");
                }
                ColType::Regnamespace => {
                    return eval_cast_named(q, &v, "regnamespace");
                }
                _ => {}
            }
            eval_cast(&v, *to)
        }
        // v1.86: AT TIME ZONE in grouped evaluation.
        Expr::AtTimeZone { expr, zone } => {
            let v = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            if v == Value::Null {
                return Ok(Value::Null);
            }
            let zone_name = match zone {
                Some(z) => {
                    match eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, z)?
                    {
                        Value::Text(s) | Value::BpChar(s) => s.to_string(),
                        Value::Null => return Ok(Value::Null),
                        other => {
                            return Err(exec_err(
                                "42883",
                                format!(
                                    "operator does not exist: {} AT TIME ZONE {}",
                                    v.type_name().to_lowercase(),
                                    other.type_name().to_lowercase()
                                ),
                            ));
                        }
                    }
                }
                None => crate::datetime::session_tz_name(),
            };
            crate::exec::eval::eval_at_time_zone(&v, &zone_name)
        }
        // v0.81: `ROW(a, b, ...)` — evaluates to a composite record with
        // PG's `f1`, `f2`, ... field names.
        // v1.43: `ROW(qual.*, ...)` — PG19 expands the star into the
        // row's field list (flat, sequential f-names), not a nested
        // whole-row value. The grouped scope shape mirrors the
        // `WholeRow` arm below (outer frames, then the group scope).
        Expr::Row(elems) => {
            let mut fields = Vec::new();
            for e in elems {
                if let Expr::WholeRow { qual } = e {
                    let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                    scopes.extend_from_slice(outer);
                    scopes.push(gscope);
                    for v in wholerow_flat_values(&scopes, qual)? {
                        fields.push((format!("f{}", fields.len() + 1), v));
                    }
                } else {
                    let v =
                        eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, e)?;
                    fields.push((format!("f{}", fields.len() + 1), v));
                }
            }
            Ok(Value::Record(fields))
        }
        // v0.81: `(expr).field` — composite field access.
        Expr::FieldAccess { expr, field } => {
            let v = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            match v {
                Value::Record(fields) => fields
                    .into_iter()
                    .find(|(n, _)| n == field)
                    .map(|(_, v)| v)
                    .ok_or_else(|| {
                        exec_err("42703", format!("column \"{}\" not found in record", field))
                    }),
                Value::Null => Ok(Value::Null),
                _ => Err(exec_err(
                    "42809",
                    "cannot access field of non-composite value".to_string(),
                )),
            }
        }
        // v0.81: `expr::named_composite` — resolves the type name against
        // the catalog (42704 if undefined), then coerces the record.
        Expr::CastNamed { expr, name } => {
            let v = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            eval_cast_named(q, &v, name)
        }
        Expr::Concat(a, b) => {
            let va = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, a)?;
            let vb = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, b)?;
            eval_concat(&va, &vb)
        }
        // v1.82: JSON extraction operators (PG19 jsonfuncs.c).
        Expr::JsonOp { op, left, right } => {
            let va = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, left,
            )?;
            let vb = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, right,
            )?;
            eval_json_op(*op, &va, &vb)
        }
        // v0.79: real array expressions (operands evaluate in the
        // grouped scope, like every other scalar expression here).
        Expr::ArrayCtor { elems, nested } => {
            let mut vals = Vec::with_capacity(elems.len());
            for e in elems {
                vals.push(eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, e,
                )?);
            }
            array_ctor_from_vals(vals, *nested, false)
        }
        Expr::Subscript { array, indices } => {
            let va = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, array,
            )?;
            let mut idx_vals = Vec::with_capacity(indices.len());
            for i in indices {
                idx_vals.push(eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, i,
                )?);
            }
            eval_subscript_vals(&va, &idx_vals)
        }
        Expr::Slice { array, bounds } => {
            let va = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, array,
            )?;
            let mut bound_vals = Vec::with_capacity(bounds.len());
            for (l, u) in bounds {
                let lo = match l {
                    Some(l) => Some(eval_grouped(
                        q, outer, gscope, schema, rows, idxs, key_vals, group_by, l,
                    )?),
                    None => None,
                };
                let hi = match u {
                    Some(u) => Some(eval_grouped(
                        q, outer, gscope, schema, rows, idxs, key_vals, group_by, u,
                    )?),
                    None => None,
                };
                bound_vals.push((lo, hi));
            }
            eval_slice_vals(&va, &bound_vals)
        }
        Expr::Like {
            expr,
            pattern,
            not,
            ilike,
            escape,
        } => {
            let va = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            let vb = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, pattern,
            )?;
            let ve = match escape {
                Some(e) => Some(eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, e,
                )?),
                None => None,
            };
            eval_like(&va, &vb, ve.as_ref(), *not, *ilike)
        }
        // v0.68: regex match operators.
        Expr::Regex {
            expr,
            pattern,
            not,
            case_insensitive,
        } => {
            let va = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            let vb = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, pattern,
            )?;
            eval_regex_match(&va, &vb, *not, *case_insensitive)
        }
        Expr::Between {
            expr,
            low,
            high,
            neg,
        } => {
            let v = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            let lo = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, low,
            )?;
            let hi = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, high,
            )?;
            eval_between(&v, &lo, &hi, *neg)
        }
        Expr::IsBool { expr, neg, val } => {
            let v = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, expr,
            )?;
            eval_is_bool(&v, *neg, *val)
        }
        Expr::Func { name, args } => {
            // v2.63: a call whose arguments contain no aggregate at
            // this level may still need the engine (set_config,
            // current_setting, row_security_active, the pg_get_*
            // family, zero-arg current_user/session_user, ...). The
            // value-only dispatch below 42883s all of those when they
            // sit beside an aggregate (`set_config(...) || string_agg
            // (...)`, `current_user || max(...)`). PG evaluates such
            // calls once per group with the group's representative
            // row, which is exactly eval_expr over the chained scopes.
            let bare_name = name.rsplit('.').next().unwrap_or(name.as_str());
            if !crate::exec::cte::contains_agg(e)
                && matches!(
                    bare_name,
                    "set_config"
                        | "current_setting"
                        | "current_user"
                        | "current_role"
                        | "session_user"
                        | "user"
                        | "current_catalog"
                        | "current_database"
                        | "row_security_active"
                )
            {
                let gsc = Scope {
                    schema: gscope.schema,
                    row: gscope.row,
                    prov: gscope.prov,
                };
                let mut chained: Vec<Scope> = outer.to_vec();
                chained.push(gsc);
                return eval_expr(q, &chained, e);
            }
            // v1.27: PG19 ProjectSet-over-Agg — an SRF call collected
            // for fan-out evaluates to its current row's value.
            // `project_group_expanded` sets `q.srf_vals` per fanned row;
            // subqueries run with a fresh Q (empty `srf_vals`), so this
            // only fires for the item's own expression tree.
            if let Some((_, v)) = q.srf_vals.iter().find(|(call, _)| call == e) {
                return Ok(v.clone());
            }
            // v0.95: resolve `name => expr` named arguments to positional
            // order (PG19). Zero-cost when absent.
            let __owned: Vec<Expr>;
            let args: &[Expr] = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
                __owned = resolve_named_args(q.eng, name, args)?;
                &__owned
            } else {
                args
            };
            // v0.97: pg_typeof static typing (same as the scalar
            // `eval_func` path): domain-typed arguments report the
            // domain name. Grouped scopes chain outer scopes plus the
            // grouping scope, like the regclass coercion below.
            if name == "pg_typeof" && args.len() == 1 {
                let gsc = Scope {
                    schema: gscope.schema,
                    row: gscope.row,
                    prov: gscope.prov,
                };
                let mut chained: Vec<Scope> = outer.to_vec();
                chained.push(gsc);
                if let Some(dname) = pg_typeof_domain_name(q, &chained, &args[0]) {
                    // PG19 still evaluates the argument; only the
                    // reported name is static.
                    eval_grouped(
                        q, outer, gscope, schema, rows, idxs, key_vals, group_by, &args[0],
                    )?;
                    return Ok(Value::text(dname));
                }
                let v = eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, &args[0],
                )?;
                return Ok(Value::text(v.type_name()));
            }
            // v0.47: an SRF in the select list that is also a GROUP BY
            // key reads the group's key value. PG19 expands such SRFs
            // below the aggregate (ProjectSet under Agg), so the
            // targetlist reference is the grouped value, not a fresh
            // scalar call.
            if is_builtin_srf(name) {
                for (i, g) in group_by.iter().enumerate() {
                    if e == g {
                        return Ok(key_vals[i].clone());
                    }
                }
            }
            // v0.37: pg_column_compression and pg_relation_size need
            // engine/provenance access; they cannot go through the pure
            // eval_func_vals path.
            if name == "pg_column_compression" {
                if args.len() != 1 {
                    return Err(exec_err(
                        "42883",
                        "function pg_column_compression() does not exist".to_string(),
                    ));
                }
                // Build scopes from gscope + outer for the type lookup.
                // Grouped values are always computed inline, so there is
                // no base row to attribute (use_prov = false).
                let mut scopes = Vec::with_capacity(outer.len() + 1);
                scopes.extend_from_slice(outer);
                scopes.push(gscope);
                let v = eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, &args[0],
                )?;
                return pg_column_compression_value(q, &scopes, &args[0], &v, false);
            }
            // v2.42: the SQL/XML mapping functions need engine access
            // (nested SPI queries); grouped context evaluates their
            // plain arguments here.
            if matches!(
                name.as_str(),
                "table_to_xml" | "query_to_xml" | "schema_to_xml"
            ) {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    let v =
                        eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, a)?;
                    vals.push(v);
                }
                if vals.len() != 4 {
                    return Err(exec_err(
                        "42883",
                        format!("function {name} with the given argument count does not exist"),
                    ));
                }
                return super::funcs::eval_to_xml_vals(
                    q, name, &vals[0], &vals[1], &vals[2], &vals[3],
                );
            }
            if name == "pg_relation_size" {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    let v =
                        eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, a)?;
                    vals.push(v);
                }
                check_builtin_arity(name, &vals)?;
                return eval_pg_relation_size(q, &vals);
            }
            if name == "pg_relation_is_updatable" || name == "pg_column_is_updatable" {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    let v =
                        eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, a)?;
                    vals.push(v);
                }
                check_builtin_arity(name, &vals)?;
                return if name == "pg_relation_is_updatable" {
                    eval_pg_relation_is_updatable(q, &vals)
                } else {
                    eval_pg_column_is_updatable(q, &vals)
                };
            }
            // v1.90: SQL/JSON constructors in grouped context — their
            // arguments may contain aggregates (JSON_OBJECT over
            // JSON_OBJECTAGG), so they evaluate through eval_grouped.
            {
                let gsc = Scope {
                    schema: gscope.schema,
                    row: gscope.row,
                    prov: gscope.prov,
                };
                let mut chained: Vec<Scope> = outer.to_vec();
                chained.push(gsc);
                let mut ev = |qq: &mut Q, e: &Expr| {
                    eval_grouped(qq, outer, gscope, schema, rows, idxs, key_vals, group_by, e)
                };
                if let Some(r) = try_eval_ctor_func(q, &chained, name, args, &mut ev) {
                    return r;
                }
            }
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                // v0.90: `VARIADIC expr` — expand the array into individual
                // args (grouped path). A NULL array makes the call NULL.
                if let Some(inner) = is_variadic_marker(a) {
                    let v = eval_grouped(
                        q, outer, gscope, schema, rows, idxs, key_vals, group_by, inner,
                    )?;
                    match expand_variadic_value(v)? {
                        // v1.24: PG19 text_format() treats VARIADIC NULL
                        // as a zero-length array; every other variadic
                        // builtin makes the whole call NULL.
                        None if variadic_null_expands_empty(name) => {
                            continue;
                        }
                        None => return Ok(Value::Null),
                        Some(expanded) => {
                            for ev in expanded {
                                vals.push(normalize_func_arg(name, ev));
                            }
                            continue;
                        }
                    }
                }
                let v = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, a)?;
                vals.push(normalize_func_arg(name, v));
            }
            // v0.9: sequence functions need engine access; they cannot
            // go through the pure eval_func_vals path.
            // v0.98: lastval() also needs engine access (session state).
            if matches!(name.as_str(), "nextval" | "currval" | "setval" | "lastval") {
                check_builtin_arity(name, &vals)?;
                let (eng, snap, own, session) = (&mut *q.eng, &*q.snap, q.own, q.session);
                return eval_sequence_func(
                    eng,
                    snap,
                    own,
                    session,
                    q.role,
                    q.read_only,
                    name,
                    &vals,
                );
            }
            // v0.91: hidden `__any_all_array` builtin (desugared from
            // `expr op ANY|ALL|SOME (array_expr)`); needs engine access
            // for user-defined operators. Build scopes like
            // pg_column_compression above.
            if name == "__any_all_array" {
                let mut scopes = Vec::with_capacity(outer.len() + 1);
                scopes.extend_from_slice(outer);
                scopes.push(gscope);
                return eval_any_all_array(q, &scopes, &vals);
            }
            // Grouped context: no correlated subqueries inside function
            // args here (subqueries take the eval_expr path); dispatch on
            // pre-evaluated values.
            eval_func_vals(name, &vals)
        }
        Expr::Extract { field, from } => {
            let v = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, from,
            )?;
            eval_extract(field, &v)
        }
        Expr::Cmp { op, left, right } => {
            let va = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, left,
            )?;
            let vb = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, right,
            )?;
            // v0.38: regclass/oid binary coercion (below). The grouped
            // scope chain is outer scopes plus the grouping scope.
            let gsc = Scope {
                schema: gscope.schema,
                row: gscope.row,
                prov: gscope.prov,
            };
            let mut chained: Vec<Scope> = outer.to_vec();
            chained.push(gsc);
            let (va, vb) = coerce_regclass_cmp(q, &chained, left, right, va, vb)?;
            // v0.57: name-vs-unknown-literal truncation (PG19 namein).
            let (va, vb) = coerce_name_cmp(&chained, left, right, va, vb);
            eval_cmp_vals(*op, &va, &vb)
        }
        Expr::And(a, b) => {
            let va = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, a)?;
            let vb = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, b)?;
            eval_and_vals(&va, &vb)
        }
        Expr::Or(a, b) => {
            let va = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, a)?;
            let vb = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, b)?;
            eval_or_vals(&va, &vb)
        }
        Expr::Not(x) => {
            let v = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, x)?;
            eval_not_val(&v)
        }
        Expr::BitNot(x) => {
            let v = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, x)?;
            eval_bitnot_val(&v)
        }
        Expr::Neg(x) => {
            let v = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, x)?;
            eval_neg_val(&v)
        }
        // v0.55: CASE in the grouped path (e.g. aggregates inside arms).
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            let mut schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
            schemas.push(gscope.schema);
            let ty = case_eval_type(q.eng, q.snap, q.own, q.session, &schemas, whens, else_)?;
            eval_case(operand, whens, else_, ty, |e| {
                eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, e)
            })
        }
        Expr::IsNull { expr: x, neg } => {
            let v = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, x)?;
            Ok(Value::Bool((v == Value::Null) != *neg))
        }
        // v0.48: `IS [NOT] DISTINCT FROM` in the grouped path.
        Expr::IsDistinctFrom { left, right, neg } => {
            let l = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, left,
            )?;
            let r = eval_grouped(
                q, outer, gscope, schema, rows, idxs, key_vals, group_by, right,
            )?;
            eval_is_distinct_from(l, r, *neg)
        }
        // v0.10: a top-level window in the select list (or ORDER BY
        // fallback) reads its precomputed value from the query's
        // window context. Nested windows never reach here: validation
        // rejects them, and window inputs are gathered separately.
        Expr::Window { wid, .. } => {
            let wctx = q
                .wctx
                .as_ref()
                .ok_or_else(|| exec_err("XX000", "internal error: window without context"))?;
            wctx.values
                .get(*wid)
                .and_then(|v| v.get(wctx.row))
                .cloned()
                .ok_or_else(|| exec_err("XX000", "internal error: window value missing"))
        }
    }
}

pub(crate) fn eval_grouped_bool(
    q: &mut Q,
    outer: &[Scope],
    gscope: Scope,
    schema: &[QCol],
    rows: &[QRow],
    idxs: &[usize],
    key_vals: &[Value],
    group_by: &[Expr],
    e: &Expr,
) -> Result<bool, ExecError> {
    let v = eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, e)?;
    check_bool(v, "HAVING")
}

/// The aggregate functions over one group's rows.
/// v0.10: `sum()` over non-null values (shared by grouped aggregates
/// and windowed aggregates).
/// v2.51: PG19's IntervalAggState accumulation shared by sum() and
/// avg() over intervals: infinite inputs are counted by sign and do
/// not enter the finite sum; mixed-sign infinities are 22008 at the
/// final. Returns (finite sum, finite count, +inf count, -inf count).
pub(crate) fn interval_accum(
    vals: &[Value],
) -> Result<(crate::datetime::Interval, i64, i64, i64), ExecError> {
    let mut sum = crate::datetime::Interval::zero();
    let mut n: i64 = 0;
    let mut pinf: i64 = 0;
    let mut ninf: i64 = 0;
    for v in vals {
        let Value::Interval(iv) = v else {
            return Err(exec_err(
                "42883",
                format!("function sum({}) does not exist", v.type_name()),
            ));
        };
        if iv.is_infinity() {
            pinf += 1;
        } else if iv.is_neg_infinity() {
            ninf += 1;
        } else {
            sum = crate::datetime::interval_add(&sum, iv).map_err(|e| exec_err("22008", e))?;
            n += 1;
        }
    }
    Ok((sum, n, pinf, ninf))
}

/// v2.51: the IntervalAggState final rule for sum/avg: mixed-sign
/// infinities error; a single sign of infinity wins outright.
pub(crate) fn interval_accum_infinity(pinf: i64, ninf: i64) -> Result<Option<Value>, ExecError> {
    if pinf > 0 && ninf > 0 {
        return Err(exec_err("22008", "interval out of range"));
    }
    if pinf > 0 {
        return Ok(Some(Value::Interval(crate::datetime::Interval::infinity())));
    }
    if ninf > 0 {
        return Ok(Some(Value::Interval(
            crate::datetime::Interval::neg_infinity(),
        )));
    }
    Ok(None)
}

pub(crate) fn sum_vals(vals: &[Value]) -> Result<Value, ExecError> {
    if vals.is_empty() {
        return Ok(Value::Null);
    }
    // v2.51: sum(interval) — PG19 interval_sum over IntervalAggState.
    if matches!(vals[0], Value::Interval(_)) {
        let (sum, _n, pinf, ninf) = interval_accum(vals)?;
        if let Some(v) = interval_accum_infinity(pinf, ninf)? {
            return Ok(v);
        }
        return Ok(Value::Interval(sum));
    }
    // v0.76: PG19 widening — sum(smallint/int) -> bigint,
    // sum(bigint) -> numeric. (v0.6's "widest input kind" rule is retired.)
    let mut cat = NumCat::Small;
    for v in vals {
        match num_cat(v) {
            Some(c) => cat = cat.max(c),
            None => {
                return Err(exec_err(
                    "42883",
                    format!("function sum({}) does not exist", v.type_name()),
                ));
            }
        }
    }
    if cat == NumCat::Numeric {
        let mut acc = Numeric::zero();
        for v in vals {
            let n = to_numeric_opt(v)
                .ok_or_else(|| exec_err("22003", "value out of range for numeric"))?;
            acc = acc
                .checked_add(&n)
                .ok_or_else(|| exec_err("22003", "numeric field overflow"))?;
        }
        Ok(Value::Numeric(acc))
    } else if cat >= NumCat::Real {
        let mut acc = 0.0;
        for v in vals {
            acc += to_f64v(v);
        }
        Ok(if cat == NumCat::Real {
            Value::Float4(acc as f32)
        } else {
            Value::Float(acc)
        })
    } else if cat == NumCat::Big {
        // v0.76: sum(bigint) -> numeric (PG19).
        let mut acc = Numeric::zero();
        for v in vals {
            let n = to_numeric_opt(v)
                .ok_or_else(|| exec_err("22003", "value out of range for numeric"))?;
            acc = acc
                .checked_add(&n)
                .ok_or_else(|| exec_err("22003", "numeric field overflow"))?;
        }
        Ok(Value::Numeric(acc))
    } else {
        // v0.76: sum(smallint/int) -> bigint (PG19).
        let mut acc: i128 = 0;
        for v in vals {
            acc = acc
                .checked_add(to_i128(v))
                .ok_or_else(|| exec_err("22003", "integer out of range"))?;
        }
        fit_int_result(NumCat::Big, acc)
    }
}

/// v0.10: `avg()` over non-null values (shared by grouped aggregates
/// and windowed aggregates).
pub(crate) fn avg_vals(vals: &[Value]) -> Result<Value, ExecError> {
    if vals.is_empty() {
        return Ok(Value::Null);
    }
    // v2.51: avg(interval) — PG19 interval_avg: the finite sum
    // divided (interval_div) by the finite count; infinities follow
    // the IntervalAggState final rule in interval_accum_infinity.
    if matches!(vals[0], Value::Interval(_)) {
        let (sum, n, pinf, ninf) = interval_accum(vals)?;
        if let Some(v) = interval_accum_infinity(pinf, ninf)? {
            return Ok(v);
        }
        let avg =
            crate::datetime::interval_div(&sum, n as f64).map_err(|e| exec_err("22008", e))?;
        return Ok(Value::Interval(avg));
    }
    // v0.6 rule kept: avg always returns double precision.
    let mut sum = 0.0;
    for v in vals {
        match num_cat(v) {
            Some(_) => sum += to_f64v(v),
            None => {
                return Err(exec_err(
                    "42883",
                    format!("function avg({}) does not exist", v.type_name()),
                ));
            }
        }
    }
    Ok(Value::Float(sum / vals.len() as f64))
}

/// v0.64: sample/population variance and stddev over non-null values,
/// following PG19's `numeric_stddev_internal` exactly. The transition
/// accumulates N, sumX, sumX2 plus NaN/±Infinity counts; the final
/// computes `N*sumX2 - sumX*sumX`, guards `<= 0` to exactly zero
/// (roundoff — with exact arithmetic this only hits constant inputs),
/// divides by `N*(N-1)` (sample) or `N*N` (population) at PG19's
/// `select_div_scale`, and takes the square root at the same rscale
/// for stddev. Sample aggregates return NULL when the total input
/// count (NaNs and infinities count, like PG) is <= 1; any NaN or
/// infinite input yields NaN.
pub(crate) fn variance_vals(
    vals: &[Value],
    name: &str,
    sample: bool,
    want_variance: bool,
) -> Result<Value, ExecError> {
    // PG has separate float8 aggregates; route any float input through
    // the f64 path (same formula, NaN/inf input -> NaN).
    if vals
        .iter()
        .any(|v| matches!(v, Value::Float(_) | Value::Float4(_)))
    {
        return variance_float_vals(vals, sample, want_variance);
    }
    let overflow = || exec_err("22003", "numeric field overflow");
    let mut n: i64 = 0;
    let mut total: i64 = 0;
    let mut nan_c: i64 = 0;
    let mut pinf_c: i64 = 0;
    let mut ninf_c: i64 = 0;
    let mut sum_x = BigDec::zero();
    let mut sum_x2 = BigDec::zero();
    // v0.64: PG19 keeps the transition sums as arbitrary-precision
    // intermediates — only the *final* result is subject to the numeric
    // digit limit. (The "sum of squares would overflow but variance
    // does not" regression vector squares 9e131071, whose 262144-digit
    // square must not 22003 here.) Accumulate on BigDec and track the
    // max input dscale for PG's rscale rules.
    let mut max_dscale: i32 = 0;
    for v in vals {
        let xv = to_numeric_opt(v).ok_or_else(|| {
            exec_err(
                "42883",
                format!("function {}({}) does not exist", name, v.type_name()),
            )
        })?;
        total += 1;
        match xv.special {
            NumericSpecial::NaN => nan_c += 1,
            NumericSpecial::PosInf => pinf_c += 1,
            NumericSpecial::NegInf => ninf_c += 1,
            NumericSpecial::Finite => {
                n += 1;
                max_dscale = max_dscale.max(xv.dscale);
                // PG squares at rscale X.dscale*2 — exact, since the
                // true square carries exactly twice the input's dscale.
                let x = BigDec::from_numeric(&xv).ok_or_else(overflow)?;
                let x2 = x.mul_exact(&x).ok_or_else(overflow)?;
                sum_x = sum_x.add(&x);
                sum_x2 = sum_x2.add(&x2);
            }
        }
    }
    if total == 0 {
        return Ok(Value::Null);
    }
    if sample && total <= 1 {
        return Ok(Value::Null);
    }
    if nan_c > 0 || pinf_c > 0 || ninf_c > 0 {
        return Ok(Value::Numeric(Numeric::nan()));
    }
    let n_bd = BigDec::from_i64(n);
    // Both products are exact (PG rounds them at sumX.dscale*2, which
    // the true products never exceed: sumX*sumX carries exactly
    // 2*sumX.dscale digits, N*sumX2 carries sumX2.dscale <= 2*max).
    let sum_x_sq = sum_x.mul_exact(&sum_x).ok_or_else(overflow)?;
    let n_sum_x2 = n_bd.mul_exact(&sum_x2).ok_or_else(overflow)?;
    let numer_bd = n_sum_x2.sub(&sum_x_sq);
    // PG's roundoff guard: with exact arithmetic the numerator is only
    // <= 0 for constant inputs, whose variance is exactly zero.
    if numer_bd.cmp(&BigDec::zero()) != Ordering::Greater {
        return Ok(Value::Numeric(Numeric::zero()));
    }
    // The numerator as a Numeric for PG19's select_div_scale (its dscale
    // is 2*max_dscale by PG's sub_var rule). from_bigdec enforces PG's
    // final-result digit limit, like make_result's weight check.
    let numer =
        Numeric::from_bigdec(&numer_bd, max_dscale.saturating_mul(2)).ok_or_else(overflow)?;
    let denom_n = if sample { n * (n - 1) } else { n * n };
    let denom = Numeric::from_i64(denom_n);
    let rscale = Numeric::div_scale_for(&numer, &denom);
    let mut res = numer.div_at_scale(&denom, rscale).ok_or_else(overflow)?;
    if !want_variance {
        // PG applies sqrt_var at the division's rscale.
        let b = BigDec::from_numeric(&res).ok_or_else(overflow)?;
        let s = b.sqrt_round(rscale).ok_or_else(overflow)?;
        res = Numeric::from_bigdec(&s, rscale).ok_or_else(overflow)?;
    }
    Ok(Value::Numeric(res))
}

/// v0.64: float8-style variance/stddev (PG's float8 aggregates) for
/// float4/float8 inputs. v2.41: the accumulation is PG19's
/// Youngs-Cramer algorithm (float.c float8_accum: state {N, Sx, Sxx}),
/// replacing the naive N*sumX2-sumX^2 formula, which lost all
/// precision on large-offset inputs (var_pop over ~1e8-offset values
/// read 0 or garbage where PG returns the exact small variance).
/// NaN or infinite input -> NaN; sample N<=1 -> NULL.
pub(crate) fn variance_float_vals(
    vals: &[Value],
    sample: bool,
    want_variance: bool,
) -> Result<Value, ExecError> {
    let (n, _sx, sxx) = float8_accum_state(vals.iter().map(to_f64v))?;
    if n == 0.0 || (sample && n < 2.0) {
        return Ok(Value::Null);
    }
    let var = if sample { sxx / (n - 1.0) } else { sxx / n };
    Ok(Value::Float(if want_variance { var } else { var.sqrt() }))
}

/// v2.41: PG19 float.c `float8_accum` over a stream of float8 values:
/// returns the {N, Sx, Sxx} transition state (Youngs-Cramer).
/// 22003 on finite-input overflow, like `float_overflow_error`.
pub(crate) fn float8_accum_state(
    xs: impl Iterator<Item = f64>,
) -> Result<(f64, f64, f64), ExecError> {
    let mut st = (0.0f64, 0.0f64, 0.0f64);
    for x in xs {
        st = float8_accum_step(st, x)?;
    }
    Ok(st)
}

/// v2.41: one PG19 `float8_accum` transition on state {N, Sx, Sxx}.
pub(crate) fn float8_accum_step(
    (n0, sx0, sxx0): (f64, f64, f64),
    x: f64,
) -> Result<(f64, f64, f64), ExecError> {
    let (mut n, mut sx, mut sxx) = (n0, sx0, sxx0);
    n += 1.0;
    sx += x;
    if n0 > 0.0 {
        let tmp = x * n - sx;
        sxx += tmp * tmp / (n * n0);
        if sx.is_infinite() || sxx.is_infinite() {
            if sx0.is_finite() && x.is_finite() {
                return Err(exec_err("22003", "value out of range: overflow"));
            }
            sxx = f64::NAN;
        }
    } else if x.is_nan() || x.is_infinite() {
        sxx = f64::NAN;
    }
    Ok((n, sx, sxx))
}

/// v2.41: PG19 `float8_combine` over two {N, Sx, Sxx} states.
pub(crate) fn float8_combine_states(
    a: (f64, f64, f64),
    b: (f64, f64, f64),
) -> Result<(f64, f64, f64), ExecError> {
    let (n1, sx1, sxx1) = a;
    let (n2, sx2, sxx2) = b;
    if n1 == 0.0 {
        return Ok(b);
    }
    if n2 == 0.0 {
        return Ok(a);
    }
    let n = n1 + n2;
    let sx = sx1 + sx2;
    let tmp = sx1 / n1 - sx2 / n2;
    let sxx = sxx1 + sxx2 + n1 * n2 * tmp * tmp / n;
    if sxx.is_infinite() && sxx1.is_finite() && sxx2.is_finite() {
        return Err(exec_err("22003", "value out of range: overflow"));
    }
    Ok((n, sx, sxx))
}

/// v2.41: PG19 float.c `float8_regr_accum` state over (Y, X) pairs:
/// {N, Sx, Sxx, Sy, Syy, Sxy, commonX, commonY} (note the C array's
/// slot order: Sx/Sxx before Sy/Syy). Strict: callers skip pairs with
/// a NULL member before folding.
#[derive(Clone, Copy, Default)]
pub(crate) struct RegrState {
    pub n: f64,
    pub sx: f64,
    pub sxx: f64,
    pub sy: f64,
    pub syy: f64,
    pub sxy: f64,
    pub common_x: f64,
    pub common_y: f64,
}

pub(crate) fn regr_accum_pairs(ys: &[Value], xs: &[Value]) -> Result<RegrState, ExecError> {
    let mut st = RegrState::default();
    for (yv, xv) in ys.iter().zip(xs.iter()) {
        st = regr_accum_step(st, to_f64v(yv), to_f64v(xv))?;
    }
    Ok(st)
}

/// v2.41: one PG19 `float8_regr_accum` transition (Y, X) on the state.
pub(crate) fn regr_accum_step(mut st: RegrState, y: f64, x: f64) -> Result<RegrState, ExecError> {
    let old_n = st.n;
    let old_sx = st.sx;
    let old_sy = st.sy;
    st.n += 1.0;
    st.sx += x;
    st.sy += y;
    if old_n > 0.0 {
        if x != st.common_x || x.is_nan() {
            st.common_x = f64::NAN;
        }
        if y != st.common_y || y.is_nan() {
            st.common_y = f64::NAN;
        }
        let tmp_x = x * st.n - st.sx;
        let tmp_y = y * st.n - st.sy;
        let scale = 1.0 / (st.n * old_n);
        if st.common_x.is_nan() {
            st.sxx += tmp_x * tmp_x * scale;
        }
        if st.common_y.is_nan() {
            st.syy += tmp_y * tmp_y * scale;
        }
        if st.common_x.is_nan() && st.common_y.is_nan() {
            st.sxy += tmp_x * tmp_y * scale;
        }
        // REL_19_STABLE (the vendored regress's branch; the local
        // 19beta3 float.c predates this): an Inf/NaN input poisons
        // its dependent sums at ANY position — "verify that we
        // handle Inf/NaN the same regardless of position"
        // (aggregates.sql). Without this, a mid-stream Inf in Y
        // left Sxy at exactly 0 when X never varied.
        if x.is_nan() || x.is_infinite() {
            st.sxx = f64::NAN;
            st.sxy = f64::NAN;
        }
        if y.is_nan() || y.is_infinite() {
            st.syy = f64::NAN;
            st.sxy = f64::NAN;
        }
        if st.sx.is_infinite()
            || st.sxx.is_infinite()
            || st.sy.is_infinite()
            || st.syy.is_infinite()
            || st.sxy.is_infinite()
        {
            let x_side = (st.sx.is_infinite() || st.sxx.is_infinite())
                && old_sx.is_finite()
                && x.is_finite();
            let y_side = (st.sy.is_infinite() || st.syy.is_infinite())
                && old_sy.is_finite()
                && y.is_finite();
            let xy_side = st.sxy.is_infinite()
                && old_sx.is_finite()
                && x.is_finite()
                && old_sy.is_finite()
                && y.is_finite();
            if x_side || y_side || xy_side {
                return Err(exec_err("22003", "value out of range: overflow"));
            }
            if st.sxx.is_infinite() {
                st.sxx = f64::NAN;
            }
            if st.syy.is_infinite() {
                st.syy = f64::NAN;
            }
            if st.sxy.is_infinite() {
                st.sxy = f64::NAN;
            }
        }
    } else {
        if x.is_nan() || x.is_infinite() {
            st.sxx = f64::NAN;
            st.sxy = f64::NAN;
        }
        if y.is_nan() || y.is_infinite() {
            st.syy = f64::NAN;
            st.sxy = f64::NAN;
        }
        st.common_x = x;
        st.common_y = y;
    }
    Ok(st)
}

/// v2.41: PG19 `float8_regr_combine` over two regr states.
pub(crate) fn regr_combine_states(a: RegrState, b: RegrState) -> Result<RegrState, ExecError> {
    if a.n == 0.0 {
        return Ok(b);
    }
    if b.n == 0.0 {
        return Ok(a);
    }
    let n = a.n + b.n;
    let tmp1 = a.sx / a.n - b.sx / b.n;
    let tmp2 = a.sy / a.n - b.sy / b.n;
    let sxx = a.sxx + b.sxx + a.n * b.n * tmp1 * tmp1 / n;
    if sxx.is_infinite() && a.sxx.is_finite() && b.sxx.is_finite() {
        return Err(exec_err("22003", "value out of range: overflow"));
    }
    let syy = a.syy + b.syy + a.n * b.n * tmp2 * tmp2 / n;
    if syy.is_infinite() && a.syy.is_finite() && b.syy.is_finite() {
        return Err(exec_err("22003", "value out of range: overflow"));
    }
    let sxy = a.sxy + b.sxy + a.n * b.n * tmp1 * tmp2 / n;
    if sxy.is_infinite() && a.sxy.is_finite() && b.sxy.is_finite() {
        return Err(exec_err("22003", "value out of range: overflow"));
    }
    Ok(RegrState {
        n,
        sx: a.sx + b.sx,
        sxx,
        sy: a.sy + b.sy,
        syy,
        sxy,
        common_x: if a.common_x == b.common_x {
            a.common_x
        } else {
            f64::NAN
        },
        common_y: if a.common_y == b.common_y {
            a.common_y
        } else {
            f64::NAN
        },
    })
}

/// v2.41: is this one of the PG19 two-argument regression aggregates?
pub(crate) fn is_regr_agg(func: AggFunc) -> bool {
    matches!(
        func,
        AggFunc::RegrCount
            | AggFunc::RegrAvgX
            | AggFunc::RegrAvgY
            | AggFunc::RegrSxx
            | AggFunc::RegrSyy
            | AggFunc::RegrSxy
            | AggFunc::RegrSlope
            | AggFunc::RegrIntercept
            | AggFunc::RegrR2
            | AggFunc::Corr
            | AggFunc::CovarPop
            | AggFunc::CovarSamp
    )
}

/// v2.41: PG19 float.c regression final functions over the
/// float8_regr_accum state. `ys`/`xs` are the paired non-null inputs
/// (first / second written arguments).
pub(crate) fn regr_final(func: AggFunc, ys: &[Value], xs: &[Value]) -> Result<Value, ExecError> {
    let st = regr_accum_pairs(ys, xs)?;
    let n = st.n;
    if n < 1.0 {
        return Ok(Value::Null);
    }
    let f = |v: f64| Ok(Value::Float(v));
    match func {
        AggFunc::RegrCount => Ok(Value::BigInt(n as i64)),
        AggFunc::RegrAvgX => {
            if !st.common_x.is_nan() {
                f(st.common_x)
            } else {
                f(st.sx / n)
            }
        }
        AggFunc::RegrAvgY => {
            if !st.common_y.is_nan() {
                f(st.common_y)
            } else {
                f(st.sy / n)
            }
        }
        AggFunc::RegrSxx => f(st.sxx),
        AggFunc::RegrSyy => f(st.syy),
        AggFunc::RegrSxy => f(st.sxy),
        AggFunc::CovarPop => f(st.sxy / n),
        AggFunc::CovarSamp => {
            if n < 2.0 {
                Ok(Value::Null)
            } else {
                f(st.sxy / (n - 1.0))
            }
        }
        AggFunc::RegrSlope => {
            if st.sxx == 0.0 {
                Ok(Value::Null)
            } else {
                f(st.sxy / st.sxx)
            }
        }
        AggFunc::RegrIntercept => {
            if st.sxx == 0.0 {
                return Ok(Value::Null);
            }
            let mut dy = st.sx * st.sxy / st.sxx;
            if (dy == 0.0 || dy.is_infinite())
                && !(st.sx.is_infinite()
                    || st.sxy.is_infinite()
                    || st.sxx.is_infinite()
                    || st.sx.is_nan()
                    || st.sxy.is_nan()
                    || st.sxx.is_nan())
            {
                // PG19's frexp/ldexp rescaling for under/overflowed dy.
                let (m_sx, n_sx) = frexp(st.sx);
                let (m_sxy, n_sxy) = frexp(st.sxy);
                let (m_sxx, n_sxx) = frexp(st.sxx);
                let m_dy = m_sx * m_sxy / m_sxx;
                dy = ldexp(m_dy, n_sx + n_sxy - n_sxx);
            }
            f((st.sy - dy) / n)
        }
        AggFunc::RegrR2 => {
            if st.sxx == 0.0 {
                return Ok(Value::Null);
            }
            if st.syy == 0.0 {
                return f(1.0);
            }
            let numerator = st.sxy * st.sxy;
            let denominator = st.sxx * st.syy;
            let mut result = if numerator == 0.0
                || numerator.is_infinite()
                || denominator == 0.0
                || denominator.is_infinite()
            {
                let r = st.sxy / (st.sxx.sqrt() * st.syy.sqrt());
                r * r
            } else {
                numerator / denominator
            };
            if result > 1.0 {
                result = 1.0;
            }
            f(result)
        }
        AggFunc::Corr => {
            if st.sxx == 0.0 || st.syy == 0.0 {
                return Ok(Value::Null);
            }
            let product = st.sxx * st.syy;
            let sqrt_product = if product == 0.0 || product.is_infinite() {
                st.sxx.sqrt() * st.syy.sqrt()
            } else {
                product.sqrt()
            };
            let mut result = st.sxy / sqrt_product;
            if result < -1.0 {
                result = -1.0;
            } else if result > 1.0 {
                result = 1.0;
            }
            f(result)
        }
        _ => unreachable!("regr_final called for a non-regression aggregate"),
    }
}

/// v2.41: C `frexp` for f64: returns (mantissa in [0.5, 1), exponent).
pub(crate) fn frexp(x: f64) -> (f64, i32) {
    if x == 0.0 || !x.is_finite() {
        return (x, 0);
    }
    let bits = x.to_bits();
    let exp = (((bits >> 52) & 0x7ff) as i32) - 1022;
    if exp == -1022 {
        // Subnormal: scale up first (not hit by the suite; kept total).
        let (m, e) = frexp(x * 4503599627370496.0);
        return (m, e - 52);
    }
    let mantissa = f64::from_bits((bits & !(0x7ff_u64 << 52)) | (1022_u64 << 52));
    (mantissa, exp)
}

/// v2.41: C `ldexp` for f64.
pub(crate) fn ldexp(m: f64, e: i32) -> f64 {
    m * f64::powi(2.0, e)
}

/// v1.93: `bit_and` / `bit_or` / `bit_xor` aggregates — PG19's
/// transition function is the scalar bitwise operator, so integer
/// inputs fold through `eval_bitwise` (per-type semantics preserved)
/// and bit inputs through the varbit.c ops (equal bit lengths
/// required, 22026). NULL inputs were already skipped by the caller;
/// zero inputs yield NULL.
pub(crate) fn bit_agg_vals(func: AggFunc, vals: &[Value]) -> Result<Value, ExecError> {
    let (aop, bop): (
        ArithOp,
        fn(&BitString, &BitString) -> Result<BitString, ExecError>,
    ) = match func {
        AggFunc::BitAnd => (ArithOp::BitAnd, bit_and),
        AggFunc::BitOr => (ArithOp::BitOr, bit_or),
        AggFunc::BitXor => (ArithOp::BitXor, bit_xor),
        _ => unreachable!("bit_agg_vals called for a non-bit aggregate"),
    };
    let mut acc: Option<Value> = None;
    for v in vals {
        match (&acc, v) {
            (None, _) => {
                if !matches!(
                    v,
                    Value::SmallInt(_) | Value::Int(_) | Value::BigInt(_) | Value::BitString(_)
                ) {
                    return Err(exec_err(
                        "42883",
                        format!("function {}({}) does not exist", func.name(), v.type_name()),
                    ));
                }
                acc = Some(v.clone());
            }
            (Some(Value::BitString(x)), Value::BitString(y)) => {
                acc = Some(Value::BitString(bop(x, y)?));
            }
            (Some(_), Value::BitString(_)) | (Some(Value::BitString(_)), _) => {
                return Err(exec_err(
                    "42883",
                    format!("function {}({}) does not exist", func.name(), v.type_name()),
                ));
            }
            (Some(a), _) => {
                acc = Some(eval_bitwise(aop, a, v)?);
            }
        }
    }
    Ok(acc.unwrap_or(Value::Null))
}

/// v0.64: `bool_and` — true iff every non-null input is true, NULL when
/// there are no non-null inputs (Postgres semantics).
pub(crate) fn bool_and_vals(vals: &[Value]) -> Result<Value, ExecError> {
    let mut any = false;
    for v in vals {
        match v {
            Value::Bool(b) => {
                any = true;
                if !b {
                    return Ok(Value::Bool(false));
                }
            }
            _ => {
                return Err(exec_err(
                    "42883",
                    format!("function bool_and({}) does not exist", v.type_name()),
                ));
            }
        }
    }
    Ok(if any { Value::Bool(true) } else { Value::Null })
}

/// v2.41: `bool_or` — true iff any non-null input is true, false iff
/// every non-null input is false, NULL when there are no non-null
/// inputs (PG19 boolor_statefunc semantics).
pub(crate) fn bool_or_vals(vals: &[Value]) -> Result<Value, ExecError> {
    let mut any = false;
    for v in vals {
        match v {
            Value::Bool(b) => {
                any = true;
                if *b {
                    return Ok(Value::Bool(true));
                }
            }
            _ => {
                return Err(exec_err(
                    "42883",
                    format!("function bool_or({}) does not exist", v.type_name()),
                ));
            }
        }
    }
    Ok(if any { Value::Bool(false) } else { Value::Null })
}

// ---------------------------------------------------------------------------
// v1.30: PG19 ordered-set aggregates (WITHIN GROUP)
// ---------------------------------------------------------------------------

/// v1.30: is this `ColType` in PG's numeric category (implicitly
/// coercible to float8, like PG19's `select_common_type` unification
/// for WITHIN GROUP)?
pub(crate) fn within_group_numeric(t: &ColType) -> bool {
    matches!(
        t,
        ColType::SmallInt
            | ColType::Int
            | ColType::BigInt
            | ColType::Numeric(_)
            | ColType::Float4
            | ColType::Float
    )
}

/// v1.30: PG19 parse-time check for hypothetical-set aggregates —
/// each direct arg must unify with its sort column
/// (`select_common_type(..., "WITHIN GROUP")` → 42804 "WITHIN GROUP
/// types %s and %s cannot be matched"). Approximated: identical types
/// unify; numerics unify with numerics (PG's implicit int→float8
/// etc.); anything else must match exactly.
pub(crate) fn within_group_check_arg_types(
    q: &mut Q,
    schema: &[QCol],
    outer: &[Scope],
    direct_args: &[Expr],
    within_order_by: &[OrderTerm],
) -> Result<(), ExecError> {
    let schemas: &[&[QCol]] = std::slice::from_ref(&schema);
    let outer_schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
    for (a, o) in direct_args.iter().zip(within_order_by.iter()) {
        // Unwrap named-notation args (eval_expr unwraps them too).
        let a = match a {
            Expr::NamedArg { expr, .. } => expr.as_ref(),
            other => other,
        };
        // PG19: an untyped NULL literal coerces to the sort column's
        // type (like the percentile fractions).
        if matches!(a, Expr::Literal(Literal::Null)) {
            continue;
        }
        // PG19: an untyped string literal adopts the sort column's
        // type (select_common_type resolves UNKNOWN to the other
        // type); conversion failure surfaces at evaluation as the
        // target type's input error (e.g. 22P02 for 'fred' -> int).
        if matches!(a, Expr::Literal(Literal::Text(_))) {
            continue;
        }
        let ta = expr_type(
            &mut *q.eng,
            q.snap,
            q.own,
            q.session,
            schemas,
            &outer_schemas,
            &[],
            a,
        )?;
        let ts = expr_type(
            &mut *q.eng,
            q.snap,
            q.own,
            q.session,
            schemas,
            &outer_schemas,
            &[],
            &o.expr,
        )?;
        let stringy = |t: &ColType| {
            matches!(
                t,
                ColType::Text | ColType::Varchar(_) | ColType::Name | ColType::Char(_)
            )
        };
        if ta == ts
            || (within_group_numeric(&ta) && within_group_numeric(&ts))
            || (stringy(&ta) && stringy(&ts))
        {
            continue;
        }
        return Err(exec_err(
            "42804",
            format!(
                "WITHIN GROUP types {} and {} cannot be matched",
                ta.sql_name(),
                ts.sql_name()
            ),
        ));
    }
    Ok(())
}

/// v1.30: validate one percentile fraction (PG19
/// `orderedsetaggs.c`): NULL → None (a NULL fraction yields NULL);
/// out-of-[0,1] or NaN → 2201W "percentile value %g is not between 0
/// and 1"; a non-numeric fraction → 42883 (PG19 has no such
/// signature).
pub(crate) fn percentile_fraction_value(agg: &str, f: &Value) -> Result<Option<f64>, ExecError> {
    match f {
        Value::Null => Ok(None),
        Value::SmallInt(_)
        | Value::Int(_)
        | Value::BigInt(_)
        | Value::Numeric(_)
        | Value::Float4(_)
        | Value::Float(_) => {
            let p = to_f64v(f);
            if p < 0.0 || p > 1.0 || p.is_nan() {
                return Err(exec_err(
                    "2201W",
                    format!("percentile value {p} is not between 0 and 1"),
                ));
            }
            Ok(Some(p))
        }
        other => Err(exec_err(
            "42883",
            format!("function {}({}) does not exist", agg, other.type_name()),
        )),
    }
}

/// v1.30: is this Value in PG's numeric category (acceptable as a
/// `percentile_cont` sort input, matching `within_group_numeric`)?
pub(crate) fn within_group_numeric_value(v: &Value) -> bool {
    matches!(
        v,
        Value::SmallInt(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::Numeric(_)
            | Value::Float4(_)
            | Value::Float(_)
    )
}
/// v1.30: `percentile_cont` final step (PG19
/// `percentile_cont_final_common` with `float8_lerp`).
/// `direct` is the fraction (scalar) or fractions (array);
/// `vals` the sorted non-null sort values. PG19:
/// `first_row = floor(p*(N-1))`, `second_row = ceil(p*(N-1))`,
/// linear interpolation between them; NULL fraction → NULL; no rows
/// → NULL; NULL/empty fractions array → NULL / empty array (same
/// shape as the input); NULL elements → NULL elements.
pub(crate) fn percentile_cont_final(direct: &Value, vals: &[Value]) -> Result<Value, ExecError> {
    // No regular rows → NULL, even for the array form.
    if vals.is_empty() {
        return Ok(Value::Null);
    }
    // PG19's float8 variant: a non-numeric sort value has no such
    // signature (42883). (The static check exempts Text because
    // untyped NULL literals type as Text; real text fails here.)
    if vals.iter().any(|v| !within_group_numeric_value(v)) {
        return Err(exec_err(
            "42883",
            "function percentile_cont(float8) does not exist".to_string(),
        ));
    }
    let n = vals.len() as f64;
    let one = |p: f64| -> Value {
        let x = p * (n - 1.0);
        let first = x.floor() as usize;
        let second = x.ceil() as usize;
        if first == second {
            return vals[first].clone();
        }
        // PG19 float8_lerp: lo + proportion * (hi - lo).
        let proportion = x - first as f64;
        let lo = to_f64v(&vals[first]);
        let hi = to_f64v(&vals[second]);
        Value::Float(lo + proportion * (hi - lo))
    };
    match direct {
        Value::Array(a) => {
            let mut elems = Vec::with_capacity(a.elems.len());
            for f in &a.elems {
                match percentile_fraction_value("percentile_cont", f)? {
                    None => elems.push(Value::Null),
                    Some(p) => elems.push(one(p)),
                }
            }
            // PG19: "We make the output array the same shape as the
            // input".
            Ok(Value::Array(Box::new(ArrayVal {
                elem: ArrayElem::Float,
                dims: a.dims.clone(),
                lower: a.lower.clone(),
                elems,
            })))
        }
        f => match percentile_fraction_value("percentile_cont", f)? {
            None => Ok(Value::Null),
            Some(p) => Ok(one(p)),
        },
    }
}

/// v1.30: `percentile_disc` final step (PG19
/// `percentile_disc_final`): `rownum = ceil(p*N)` (1-based); NULL
/// fraction → NULL; no rows → NULL. Array form mirrors
/// `percentile_cont`'s shape handling.
pub(crate) fn percentile_disc_final(
    direct: &Value,
    vals: &[Value],
    elem: ArrayElem,
) -> Result<Value, ExecError> {
    // No regular rows → NULL, even for the array form.
    if vals.is_empty() {
        return Ok(Value::Null);
    }
    let n = vals.len() as f64;
    let one = |p: f64| -> Value {
        // Smallest K (1-based) with K/N >= p.
        let rownum = (p * n).ceil() as usize;
        vals[rownum.max(1) - 1].clone()
    };
    match direct {
        Value::Array(a) => {
            let mut elems = Vec::with_capacity(a.elems.len());
            for f in &a.elems {
                match percentile_fraction_value("percentile_disc", f)? {
                    None => elems.push(Value::Null),
                    Some(p) => elems.push(one(p)),
                }
            }
            Ok(Value::Array(Box::new(ArrayVal {
                elem,
                dims: a.dims.clone(),
                lower: a.lower.clone(),
                elems,
            })))
        }
        f => match percentile_fraction_value("percentile_disc", f)? {
            None => Ok(Value::Null),
            Some(p) => Ok(one(p)),
        },
    }
}

/// v1.30: `mode()` final step (PG19 `mode_final`): most frequent
/// non-null sort value; ties break to the first in sort order (the
/// first longest run of the stably-sorted input).
pub(crate) fn mode_final(vals: &[Value]) -> Result<Value, ExecError> {
    let mut best: Option<&Value> = None;
    let mut best_n = 0usize;
    let mut i = 0;
    while i < vals.len() {
        let mut n = 1;
        // Adjacent in sort order ⟺ equal under the sort's value
        // comparison (compare_values, desc/NULLS irrelevant for
        // equality).
        while i + n < vals.len()
            && compare_values(&vals[i + n], &vals[i], false, None)? == Ordering::Equal
        {
            n += 1;
        }
        // Strict `>`: the first longest run wins ties.
        if n > best_n {
            best_n = n;
            best = Some(&vals[i]);
        }
        i += n;
    }
    Ok(best.cloned().unwrap_or(Value::Null))
}

/// v1.30: PG19 `ExecQual` equality-operator semantics for
/// hypothetical `dense_rank` peer detection
/// (`execTuplesMatchPrepare` over the sort columns): two key tuples
/// are duplicates iff every column pair is non-null and canonically
/// equal — NULL never equals, not even NULL.
pub(crate) fn within_group_keys_dup(a: &[Value], b: &[Value]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for (x, y) in a.iter().zip(b.iter()) {
        match (x, y) {
            (Value::Null, _) | (_, Value::Null) => return false,
            _ => {
                let mut ka = Vec::new();
                let mut kb = Vec::new();
                value_key(x, &mut ka);
                value_key(y, &mut kb);
                if ka != kb {
                    return false;
                }
            }
        }
    }
    true
}

/// v1.30: hypothetical-set aggregate final step. `keyed` is the
/// filter-passing input rows stably sorted by the WITHIN GROUP keys
/// (NULLs kept — PG19's `ordered_set_transition_multi` never skips
/// NULLs); `direct` holds the hypothetical row's keys. Follows PG19's
/// `hypothetical_rank_common` / `hypothetical_dense_rank_final`:
/// - `rank` = 1 + #(rows strictly less) (hypothetical sorts ahead
///   of peers, flag -1)
/// - `dense_rank` = 1 + #(distinct key groups strictly less)
/// - `percent_rank` = (rank-1)/rowcount (0.0 when there are no rows)
/// - `cume_dist` = (1 + #(strictly less) + #(peers))/(rowcount+1)
///   (hypothetical sorts behind peers, flag +1; 1.0 with no rows)
#[allow(clippy::cast_possible_wrap)]
pub(crate) fn hypothetical_final(
    func: OrderedSetAgg,
    direct: &[Value],
    keyed: &[(Vec<Value>, usize)],
    within_order_by: &[OrderTerm],
) -> Result<Value, ExecError> {
    let rowcount = keyed.len() as i64;
    let mut less = 0i64;
    let mut peers = 0i64;
    let mut groups_less = 0i64;
    let mut prev: Option<&Vec<Value>> = None;
    // The input is sorted, so every strictly-less row precedes every
    // peer-or-greater row; one pass classifies all three counts.
    for (keys, _) in keyed {
        let ord = compare_window_keys(keys, direct, within_order_by)?;
        match ord {
            Ordering::Less => {
                less += 1;
                let dup = prev.is_some_and(|p| within_group_keys_dup(p, keys));
                if !dup {
                    groups_less += 1;
                }
            }
            Ordering::Equal => {
                peers += 1;
            }
            Ordering::Greater => {}
        }
        prev = Some(keys);
    }
    match func {
        OrderedSetAgg::Rank => Ok(Value::BigInt(1 + less)),
        OrderedSetAgg::DenseRank => Ok(Value::BigInt(1 + groups_less)),
        OrderedSetAgg::PercentRank => {
            if rowcount == 0 {
                Ok(Value::Float(0.0))
            } else {
                Ok(Value::Float(less as f64 / rowcount as f64))
            }
        }
        OrderedSetAgg::CumeDist => Ok(Value::Float(
            (1 + less + peers) as f64 / (rowcount + 1) as f64,
        )),
        _ => unreachable!("plain ordered-set aggregates are handled by the caller"),
    }
}

/// v1.30: evaluate a PG19 ordered-set aggregate (WITHIN GROUP) for one
/// group. Row gathering, FILTER handling, and the in-aggregate sort
/// mirror `eval_agg_func`; the final step follows PG19
/// `src/backend/utils/adt/orderedsetaggs.c`:
/// - FILTER gates the input rows before the WITHIN GROUP sort (PG19
///   builds the ordered-set sort from filter-passing rows).
/// - Direct arguments are evaluated once per group, against the
///   group's representative (first) input row — PG19's nodeAgg.c
///   evaluates them against each group's first tuple.
/// - The WITHIN GROUP sort keys are evaluated per input row and the
///   rows are stably sorted with `compare_window_keys` (the terms'
///   ASC/DESC and NULLS FIRST/LAST, exactly like PG19's tuplesort).
/// - Plain ordered-set aggregates skip NULL sort-key inputs
///   (`ordered_set_transition`); hypothetical-set aggregates keep
///   them (`ordered_set_transition_multi` never skips NULLs).
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_within_group_agg(
    q: &mut Q,
    outer: &[Scope],
    gscope: Scope,
    schema: &[QCol],
    rows: &[QRow],
    idxs: &[usize],
    func: OrderedSetAgg,
    direct_args: &[Expr],
    within_order_by: &[OrderTerm],
    filter: Option<&Expr>,
) -> Result<Value, ExecError> {
    // Per-row FILTER predicate in row scope (mirrors eval_agg_func's
    // filter_ok closure).
    let filter_ok = |q: &mut Q, i: usize| -> Result<bool, ExecError> {
        let f = match filter {
            Some(f) => f,
            None => return Ok(true),
        };
        let frame = Scope {
            schema,
            row: &rows[i].cells,
            prov: None,
        };
        let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
        buf.extend_from_slice(outer);
        buf.push(frame);
        // PG19 coerce_to_boolean with constructName "FILTER": non-TRUE
        // (incl. NULL) skips the row; non-boolean is 42804.
        check_bool(eval_expr(q, &buf, f)?, "FILTER")
    };

    // PG19 parse-time check for hypothetical-set aggregates (42804
    // "WITHIN GROUP types %s and %s cannot be matched"): each direct
    // arg must unify with its sort column. Runs before any direct-arg
    // evaluation, like PG's parse-time check.
    if func.is_hypothetical() {
        within_group_check_arg_types(q, schema, outer, direct_args, within_order_by)?;
    }

    // Direct args are evaluated once per group, against the group's
    // representative row (PG19 nodeAgg.c: each group's first tuple).
    // With no input rows PG19 never evaluates them (the transition
    // never runs): skip, since the final steps return fixed results
    // without `direct` then (and resolving a column against the
    // empty representative row would panic).
    let mut direct: Vec<Value> = Vec::with_capacity(direct_args.len());
    if !idxs.is_empty() {
        let mut rep_scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
        rep_scopes.extend_from_slice(outer);
        rep_scopes.push(gscope);
        for a in direct_args {
            direct.push(eval_expr(q, &rep_scopes, a)?);
        }
    }

    // FILTER gates the input rows (PG19 builds the ordered-set sort
    // from filter-passing rows).
    let mut visit: Vec<usize> = Vec::with_capacity(idxs.len());
    for &i in idxs {
        if filter_ok(q, i)? {
            visit.push(i);
        }
    }

    // Evaluate the WITHIN GROUP sort keys per input row, then stably
    // sort (PG19 sorts the aggregate's input before accumulation;
    // ties keep input row order). The sort_err pattern mirrors
    // eval_agg_func's in-aggregate ORDER BY.
    let mut keyed: Vec<(Vec<Value>, usize)> = Vec::with_capacity(visit.len());
    for &i in &visit {
        let frame = Scope {
            schema,
            row: &rows[i].cells,
            prov: None,
        };
        let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
        buf.extend_from_slice(outer);
        buf.push(frame);
        let mut keys = Vec::with_capacity(within_order_by.len());
        for o in within_order_by {
            keys.push(eval_expr(q, &buf, &o.expr)?);
        }
        keyed.push((keys, i));
    }
    let mut sort_err: Option<ExecError> = None;
    keyed.sort_by(|(ak, _), (bk, _)| {
        if sort_err.is_some() {
            return Ordering::Equal;
        }
        match compare_window_keys(ak, bk, within_order_by) {
            Ok(o) => o,
            Err(e) => {
                sort_err = Some(e);
                Ordering::Equal
            }
        }
    });
    if let Some(e) = sort_err {
        return Err(e);
    }

    // PG19: hypothetical-set direct args are coerced to the sort
    // columns' types (an untyped '3' becomes integer 3; 'fred'
    // fails with the target type's input error).
    if func.is_hypothetical() {
        for (j, dv) in direct.iter_mut().enumerate() {
            if matches!(dv, Value::Null) {
                continue;
            }
            let target = keyed.iter().find_map(|(keys, _)| match &keys[j] {
                Value::Null => None,
                v => Some(v),
            });
            if let Some(tv) = target {
                let tt = super::analyze::value_coltype(tv);
                let dt = super::analyze::value_coltype(dv);
                if tt != dt && !matches!(dt, ColType::Text if !matches!(dv, Value::Text(_))) {
                    if let Ok(cv) = super::cast::eval_cast(dv, tt) {
                        *dv = cv;
                    } else if matches!(dv, Value::Text(_)) {
                        // Surface the input error for untyped literals.
                        *dv = super::cast::eval_cast(dv, tt)?;
                    }
                }
            }
        }
    }

    if func.is_hypothetical() {
        return hypothetical_final(func, &direct, &keyed, within_order_by);
    }

    // Plain ordered-set aggregates: PG19 `ordered_set_transition`
    // skips NULL inputs. (All three take exactly one sort key; the
    // parser enforces the arity.)
    let vals: Vec<Value> = keyed
        .iter()
        .map(|(keys, _)| keys[0].clone())
        .filter(|v| !matches!(v, Value::Null))
        .collect();

    match func {
        OrderedSetAgg::PercentileCont => {
            // No rows → NULL without touching the fraction (PG19's
            // finalfn returns NULL on an empty tuplestore; `direct`
            // was never evaluated for an empty group).
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let d = direct
                .first()
                .expect("percentile_cont takes one direct arg");
            percentile_cont_final(d, &vals)
        }
        OrderedSetAgg::PercentileDisc => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let d = direct
                .first()
                .expect("percentile_disc takes one direct arg");
            // The array form returns the sort type's array (PG19
            // builds it from the sort column's type). Derive the
            // element from the sort expression's static type.
            let schemas: &[&[QCol]] = std::slice::from_ref(&schema);
            let outer_schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
            let sort_t = expr_type(
                &mut *q.eng,
                q.snap,
                q.own,
                q.session,
                schemas,
                &outer_schemas,
                &[],
                &within_order_by[0].expr,
            )?;
            percentile_disc_final(d, &vals, ArrayElem::of(&sort_t))
        }
        OrderedSetAgg::Mode => mode_final(&vals),
        _ => unreachable!("hypothetical-set aggregates are handled above"),
    }
}

pub(crate) fn eval_agg_func(
    q: &mut Q,
    outer: &[Scope],
    schema: &[QCol],
    rows: &[QRow],
    idxs: &[usize],
    func: AggFunc,
    arg: Option<&Expr>,
    distinct: bool,
    arg2: Option<&Expr>,
    // v0.92: ORDER BY inside the aggregate call (PG19 docs §4.2.7).
    order_by: &[OrderTerm],
    // v1.29: FILTER (WHERE ...) — only input rows where this is TRUE
    // feed the transition (PG19 nodeAgg.c folds aggfilter into the
    // transition expression). Evaluated per input row in row scope;
    // groups are still formed from all rows.
    filter: Option<&Expr>,
) -> Result<Value, ExecError> {
    // v1.29: per-row FILTER predicate in row scope (mirrors the scope
    // construction of the visit loop below).
    let filter_ok = |q: &mut Q, i: usize| -> Result<bool, ExecError> {
        let f = match filter {
            Some(f) => f,
            None => return Ok(true),
        };
        let frame = Scope {
            schema,
            row: &rows[i].cells,
            prov: None,
        };
        let scopes_storage: Vec<Scope>;
        let scopes: &[Scope] = if outer.is_empty() {
            std::slice::from_ref(&frame)
        } else {
            let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            buf.extend_from_slice(outer);
            buf.push(frame);
            scopes_storage = buf;
            &scopes_storage
        };
        // PG19 coerce_to_boolean with constructName "FILTER": non-TRUE
        // (incl. NULL) skips the row; non-boolean is 42804.
        check_bool(eval_expr(q, scopes, f)?, "FILTER")
    };
    if func == AggFunc::Count && arg.is_none() {
        // v1.29: COUNT(*) with FILTER counts only the rows passing the
        // filter (PG19: the filter gates the transition input).
        if filter.is_some() {
            let mut n: i64 = 0;
            for &i in idxs {
                if filter_ok(q, i)? {
                    n += 1;
                }
            }
            return Ok(Value::BigInt(n));
        }
        return Ok(Value::BigInt(idxs.len() as i64));
    }
    let a = arg.expect("non-COUNT aggregates take an argument");
    // v1.90: SQL/JSON constructor aggregates carry their options on
    // a __jsonagg_opt marker around the value argument; strip it so
    // the collector evaluates the bare value expression.
    let mut jopts = super::json::JsonAggOpts::default();
    let (a, arg2) = match func {
        AggFunc::JsonArrayAgg => {
            let (inner, o) = super::json::jsonagg_opt_unwrap(a);
            if let Some(o) = o {
                jopts = o;
            }
            (inner, arg2)
        }
        AggFunc::JsonObjectAggSql => {
            let (inner, o) = super::json::jsonagg_opt_unwrap(
                arg2.expect("json_objectagg takes a value argument"),
            );
            if let Some(o) = o {
                jopts = o;
            }
            (a, Some(inner))
        }
        _ => (a, arg2),
    };
    let _ = &jopts;
    // v1.29: FILTER applies at the aggregate's input — before the
    // in-aggregate ORDER BY sort (PG19 builds the sort from
    // filter-passing rows) and before DISTINCT dedup.
    let mut visit: Vec<usize> = idxs.to_vec();
    if filter.is_some() {
        let mut kept = Vec::with_capacity(visit.len());
        for &i in &visit {
            if filter_ok(q, i)? {
                kept.push(i);
            }
        }
        visit = kept;
    }
    // v0.92: ORDER BY inside the aggregate — evaluate the sort keys
    // per input row, then visit rows in sorted order (PG sorts the
    // aggregate's input before accumulation). Stable: ties keep input
    // row order.
    if !order_by.is_empty() {
        let mut keyed: Vec<(Vec<Value>, usize)> = Vec::with_capacity(idxs.len());
        for &i in &visit {
            let frame = Scope {
                schema,
                row: &rows[i].cells,
                prov: None,
            };
            let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            buf.extend_from_slice(outer);
            buf.push(frame);
            let mut keys = Vec::with_capacity(order_by.len());
            for o in order_by {
                keys.push(eval_expr(q, &buf, &o.expr)?);
            }
            keyed.push((keys, i));
        }
        let mut sort_err: Option<ExecError> = None;
        keyed.sort_by(|(ak, _), (bk, _)| {
            if sort_err.is_some() {
                return Ordering::Equal;
            }
            match compare_window_keys(ak, bk, order_by) {
                Ok(o) => o,
                Err(e) => {
                    sort_err = Some(e);
                    Ordering::Equal
                }
            }
        });
        if let Some(e) = sort_err {
            return Err(e);
        }
        visit = keyed.into_iter().map(|(_, i)| i).collect();
    }
    // v1.90: post-FILTER/ORDER input-row count: JSON_ARRAYAGG and
    // JSON_OBJECTAGG distinguish zero input rows (-> NULL) from
    // rows that are all ABSENT ON NULL (-> [] / {}).
    let jagg_saw_input = !visit.is_empty();
    // `visit.len() == idxs.len()` is an exact upper bound: the loop
    // below pushes at most one value per visited row (NULLs are
    // skipped, never adding to the count), so this avoids the 0->4->8->16
    // reallocation churn `Vec::new()` would otherwise pay per group.
    let mut vals: Vec<Value> = Vec::with_capacity(visit.len());
    // string_agg evaluates (value, delimiter) per row; the delimiter
    // may be NULL per-row (then it defaults to "") while a NULL value
    // still skips the row, like Postgres.
    let mut delims: Vec<Value> = Vec::new();
    for &i in &visit {
        let frame = Scope {
            schema,
            row: &rows[i].cells,
            prov: None,
        };
        let scopes_storage: Vec<Scope>;
        let scopes: &[Scope] = if outer.is_empty() {
            std::slice::from_ref(&frame)
        } else {
            let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            buf.extend_from_slice(outer);
            buf.push(frame);
            scopes_storage = buf;
            &scopes_storage
        };
        // Aggregate arguments cannot nest aggregates (the parser allows
        // the syntax; fail like Postgres rather than recursing forever).
        let v = eval_expr(q, scopes, a)?;
        if is_regr_agg(func) {
            // v2.41: regression aggregates are strict in both args
            // (PG19 float8_regr_accum runs only when both are
            // non-null): Y rides `vals`, X rides the `delims` channel.
            let x = eval_expr(
                q,
                scopes,
                arg2.expect("regression aggregates take two arguments"),
            )?;
            if crate::storage::value_is_null(&v) || crate::storage::value_is_null(&x) {
                continue;
            }
            vals.push(v);
            delims.push(x);
        } else if func == AggFunc::StringAgg {
            let d = eval_expr(q, scopes, arg2.expect("string_agg takes a delimiter"))?;
            // v0.73: whole-row null test (see the general filter below).
            if crate::storage::value_is_null(&v) {
                continue;
            }
            vals.push(v);
            delims.push(d);
        // v1.84: json_object_agg/jsonb_object_agg evaluate the value
        // argument per row into `delims` (StringAgg's channel) and
        // keep every row: a NULL key errors at finalize, a NULL value
        // becomes a JSON null (PG19 json_objectagg_transfn).
        // v1.90: JSON_OBJECTAGG rides the same channel.
        } else if matches!(
            func,
            AggFunc::JsonObjectAgg | AggFunc::JsonbObjectAgg | AggFunc::JsonObjectAggSql
        ) {
            let d = eval_expr(
                q,
                scopes,
                arg2.expect("json_object_agg takes a value argument"),
            )?;
            vals.push(v);
            delims.push(d);
        // v1.90: JSON_ARRAYAGG — SQL NULL inputs are kept in `vals`
        // only under NULL ON NULL; the ABSENT rule tests the exact
        // NULL datum (a whole-row record is a value, not a null).
        } else if func == AggFunc::JsonArrayAgg {
            if v != Value::Null || jopts.null_on_null {
                vals.push(v);
            }
        // v0.73: a whole-row value counts as null iff every field is
        // null (PG19: `count(t.*)` skips null-extended outer-join rows).
        // v0.92: array_agg keeps NULL inputs — PG19 "Collects all the
        // input values, including nulls, into an array".
        // v1.84: json_agg/jsonb_agg also keep NULL inputs (rendered as
        // JSON null per row).
        } else if func == AggFunc::ArrayAgg
            || matches!(func, AggFunc::JsonAgg | AggFunc::JsonbAgg)
            || !crate::storage::value_is_null(&v)
        {
            vals.push(v);
        }
    }
    // DISTINCT: dedupe on the canonical grouping key. NULLs were
    // removed above for every aggregate except array_agg (which keeps
    // them per PG19); the NULL key is deterministic, so multiple NULLs
    // still collapse to one — Postgres' "DISTINCT treats NULLs as
    // equal". v0.92: Postgres deduplicates DISTINCT aggregate input
    // ROWS, so for string_agg the key is (value, delimiter), not the
    // value alone.
    if distinct {
        let mut seen: Vec<Vec<u8>> = Vec::new();
        let mut kept: Vec<usize> = Vec::new();
        for (i, v) in vals.iter().enumerate() {
            let mut k = Vec::new();
            value_key(v, &mut k);
            if matches!(
                func,
                AggFunc::StringAgg
                    | AggFunc::JsonObjectAgg
                    | AggFunc::JsonbObjectAgg
                    | AggFunc::JsonObjectAggSql
            ) || is_regr_agg(func)
            {
                if let Some(d) = delims.get(i) {
                    value_key(d, &mut k);
                }
            }
            if !seen.contains(&k) {
                seen.push(k);
                kept.push(i);
            }
        }
        let new_vals: Vec<Value> = kept.iter().map(|&i| vals[i].clone()).collect();
        vals = new_vals;
        // delims is only populated for string_agg; other aggregates
        // have no second argument to deduplicate.
        if !delims.is_empty() {
            let new_delims: Vec<Value> = kept.iter().map(|&i| delims[i].clone()).collect();
            delims = new_delims;
        }
    }
    // v2.50: min/max over an enum-typed argument pick by label
    // position (PG19 enum btree ordering), not lexically.
    if matches!(func, AggFunc::Min | AggFunc::Max) {
        let frame = Scope {
            schema,
            row: &[],
            prov: None,
        };
        let scopes_storage: Vec<Scope>;
        let scopes: &[Scope] = if outer.is_empty() {
            std::slice::from_ref(&frame)
        } else {
            let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            buf.extend_from_slice(outer);
            buf.push(frame);
            scopes_storage = buf;
            &scopes_storage
        };
        if let Some(tname) = enum_operand_type(q, scopes, a) {
            if let Some(labels) = enum_type_labels(&q.eng.db, &tname) {
                let mut best: Option<(&Value, usize)> = None;
                for v in &vals {
                    if let Value::Text(s) | Value::BpChar(s) = v {
                        if let Some(p) = enum_label_pos(&labels, s) {
                            let better = match best {
                                None => true,
                                Some((_, bp)) => {
                                    if func == AggFunc::Min {
                                        p < bp
                                    } else {
                                        p > bp
                                    }
                                }
                            };
                            if better {
                                best = Some((v, p));
                            }
                        }
                    }
                }
                return Ok(best.map(|(v, _)| v.clone()).unwrap_or(Value::Null));
            }
        }
    }
    match func {
        AggFunc::Count => Ok(Value::BigInt(vals.len() as i64)),
        AggFunc::Sum => sum_vals(&vals),
        AggFunc::Avg => avg_vals(&vals),
        AggFunc::BoolAnd => bool_and_vals(&vals),
        AggFunc::BoolOr => bool_or_vals(&vals),
        // v2.41: any_value — the collector already skipped NULLs, so
        // the first surviving value is PG19's first non-null input.
        AggFunc::AnyValue => Ok(vals.first().cloned().unwrap_or(Value::Null)),
        AggFunc::RegrCount
        | AggFunc::RegrAvgX
        | AggFunc::RegrAvgY
        | AggFunc::RegrSxx
        | AggFunc::RegrSyy
        | AggFunc::RegrSxy
        | AggFunc::RegrSlope
        | AggFunc::RegrIntercept
        | AggFunc::RegrR2
        | AggFunc::Corr
        | AggFunc::CovarPop
        | AggFunc::CovarSamp => regr_final(func, &vals, &delims),
        AggFunc::BitAnd | AggFunc::BitOr | AggFunc::BitXor => bit_agg_vals(func, &vals),
        AggFunc::VarianceSamp => variance_vals(&vals, "variance", true, true),
        AggFunc::VariancePop => variance_vals(&vals, "var_pop", false, true),
        AggFunc::StddevSamp => variance_vals(&vals, "stddev", true, false),
        AggFunc::StddevPop => variance_vals(&vals, "stddev_pop", false, false),
        AggFunc::Min | AggFunc::Max => {
            let mut best: Option<&Value> = None;
            for v in &vals {
                match best {
                    None => best = Some(v),
                    Some(b) => {
                        let ord = cmp_ordering(v, b, CmpOp::Lt)?.expect("non-null values compare");
                        let better = if func == AggFunc::Min {
                            ord == Ordering::Less
                        } else {
                            ord == Ordering::Greater
                        };
                        if better {
                            best = Some(v);
                        }
                    }
                }
            }
            Ok(best.cloned().unwrap_or(Value::Null))
        }
        AggFunc::StringAgg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            // v2.41: PG19 string_agg(bytea, bytea) — byte concatenation
            // with the per-row delimiter (NULL delimiter = none).
            if matches!(vals[0], Value::Bytea(_)) {
                let mut out: Vec<u8> = Vec::new();
                for (i, v) in vals.iter().enumerate() {
                    let b = match v {
                        Value::Bytea(b) => b,
                        other => {
                            return Err(exec_err(
                                "42883",
                                format!(
                                    "function string_agg(bytea, {}) does not exist",
                                    other.type_name()
                                ),
                            ));
                        }
                    };
                    if i > 0 {
                        match &delims[i] {
                            Value::Null => {}
                            Value::Bytea(d) => out.extend_from_slice(d),
                            // An untyped string literal delimiter is
                            // cast to bytea by PG's resolution of
                            // string_agg(bytea, bytea).
                            Value::Text(d) => out.extend_from_slice(d.as_bytes()),
                            Value::BpChar(d) => {
                                out.extend_from_slice(crate::storage::rtrim_spaces(d).as_bytes())
                            }
                            other => {
                                return Err(exec_err(
                                    "42883",
                                    format!(
                                        "function string_agg(bytea, {}) does not exist",
                                        other.type_name()
                                    ),
                                ));
                            }
                        }
                    }
                    out.extend_from_slice(b);
                }
                return Ok(Value::Bytea(out));
            }
            let mut out = String::new();
            for (i, v) in vals.iter().enumerate() {
                let s = match v {
                    Value::Text(t) => t.clone(),
                    // v0.35: PG coerces bpchar string_agg inputs to text.
                    Value::BpChar(t) => crate::storage::rtrim_spaces(t).into(),
                    other => {
                        return Err(exec_err(
                            "42883",
                            format!("function string_agg({}) does not exist", other.type_name()),
                        ));
                    }
                };
                if i > 0 {
                    // NULL delimiter = no separator (Postgres rule).
                    match &delims[i] {
                        Value::Null => {}
                        Value::Text(d) => out.push_str(d),
                        other => {
                            return Err(exec_err(
                                "42883",
                                format!(
                                    "function string_agg(text, {}) does not exist",
                                    other.type_name()
                                ),
                            ));
                        }
                    }
                }
                out.push_str(&s);
            }
            Ok(Value::text(out))
        }
        // v0.92: `array_agg(x)` — PG19 semantics live in
        // array_agg_final (NULLs kept for scalar input; 22004/2202E
        // errors for bad array inputs); zero input rows -> NULL.
        // `array_ctor_from_vals` implements PG's common-type
        // resolution and per-value coercion for ARRAY[...] literals.
        // The static argument type picks the overload (PG resolves
        // array_agg(anyarray) statically); the query schema lets
        // column references resolve to array types.
        AggFunc::ArrayAgg => array_agg_final(vals, expr_is_statically_array(a, Some(schema))),
        // v1.84: json_agg — json.c's AccumJsonArray: elements joined
        // ", ", with an extra "\n " before non-first elements whose
        // category is array or composite; NULLs render as null; zero
        // rows yield NULL (no transition ever ran).
        AggFunc::JsonAgg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut out = String::from("[");
            for (i, v) in vals.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                    if matches!(v, Value::Array(_) | Value::Record(_)) {
                        out.push_str("\n ");
                    }
                }
                datum_to_json_text(v, &mut out);
            }
            out.push(']');
            Ok(Value::text(out))
        }
        AggFunc::JsonbAgg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut elems = Vec::with_capacity(vals.len());
            for v in &vals {
                elems.push(datum_to_jsonb(v)?);
            }
            Ok(Value::jsonb(JsonbVal::Array(elems).render()))
        }
        // v2.42: xmlagg — PG's transition is xmlconcat2 (strict, so
        // NULL inputs are skipped); the final value is the content
        // concatenation with declarations stripped. Zero non-null
        // inputs yield NULL.
        AggFunc::XmlAgg => {
            let mut out = String::new();
            let mut any = false;
            for v in &vals {
                let Some(t) = super::xml::arg_xml_text(v)? else {
                    continue;
                };
                any = true;
                let doc = super::xml::parse_xml(&t, false).map_err(|e| e.to_exec())?;
                for n in &doc.nodes {
                    super::xml::serialize_node(n, &mut out);
                }
            }
            if !any {
                return Ok(Value::Null);
            }
            Ok(Value::xml(out))
        }
        // v1.84: json_object_agg — "{ " + `"key" : value` pairs joined
        // ", " + "}"; a NULL key is 22004 (PG raises it in the
        // transition function; finalize is observationally equal).
        AggFunc::JsonObjectAgg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut out = String::from("{ ");
            for (i, (k, v)) in vals.iter().zip(delims.iter()).enumerate() {
                if *k == Value::Null {
                    return Err(exec_err("22004", "null value not allowed for object key"));
                }
                if i > 0 {
                    out.push_str(", ");
                }
                let kt = json_key_text(k)?;
                out.push('"');
                escape_json_into(&kt, &mut out);
                out.push_str("\" : ");
                datum_to_json_text(v, &mut out);
            }
            out.push('}');
            Ok(Value::text(out))
        }
        // v1.90: JSON_ARRAYAGG — zero input rows -> NULL (PG has no
        // initcond); otherwise the constructor array over the kept
        // values (NULLs already filtered unless NULL ON NULL).
        AggFunc::JsonArrayAgg => {
            if !jagg_saw_input {
                return Ok(Value::Null);
            }
            let cat = super::json::ctor_cat_shallow(&q.eng.db, a);
            let rows: Vec<super::json::CtorArg> = vals
                .iter()
                .map(|v| super::json::CtorArg {
                    v: v.clone(),
                    cat,
                    fmt: jopts.fmt,
                    enc: jopts.enc,
                    cast_to_json: false,
                })
                .collect();
            super::json::ctor_build_array(q, rows, !jopts.null_on_null, &jopts.spec, true)
        }
        // v1.90: JSON_OBJECTAGG — zero input rows -> NULL; pairs
        // ride the (vals, delims) channels like json_object_agg.
        AggFunc::JsonObjectAggSql => {
            if !jagg_saw_input {
                return Ok(Value::Null);
            }
            let kcat = super::json::ctor_cat_shallow(&q.eng.db, a);
            // v2.50: JSONTYPE_CAST keys (implicit cast to json) are
            // 22023 for OBJECTAGG too, same as JSON_OBJECT.
            let kcast = match a {
                crate::sql::Expr::CastNamed { name, .. } => {
                    super::json::named_type_implicit_json_cast(&q.eng.db, name)
                }
                _ => false,
            };
            let vcat = super::json::ctor_cat_shallow(
                &q.eng.db,
                arg2.expect("json_objectagg value argument"),
            );
            let pairs: Vec<(super::json::CtorArg, super::json::CtorArg)> = vals
                .iter()
                .zip(delims.iter())
                .map(|(k, v)| {
                    (
                        super::json::CtorArg {
                            v: k.clone(),
                            cat: kcat,
                            fmt: false,
                            enc: 0,
                            cast_to_json: kcast,
                        },
                        super::json::CtorArg {
                            v: v.clone(),
                            cat: vcat,
                            fmt: jopts.fmt,
                            enc: jopts.enc,
                            cast_to_json: false,
                        },
                    )
                })
                .collect();
            super::json::ctor_build_object(
                q,
                pairs,
                !jopts.null_on_null,
                jopts.unique,
                &jopts.spec,
                true,
            )
        }
        // v1.88: range_agg — the union of all input ranges as a
        // multirange. vals holds only non-NULL inputs (the collector
        // filters them, matching PG's strict transition).
        // v1.91 correction (PG19 range_agg_finalfn): "return NULL if
        // we had zero inputs, like other aggregates" — zero NON-NULL
        // inputs yield NULL, not '{}'. (An empty range / empty
        // multirange input still counts as an input and yields '{}';
        // v1.88's initcond reading was wrong.)
        AggFunc::RangeAgg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut ranges: Vec<RangeVal> = Vec::new();
            let mut elem_name: Option<(RangeElem, Option<String>)> = None;
            for v in &vals {
                match v {
                    Value::Range(r) => {
                        elem_name = Some((r.elem, r.name.clone()));
                        ranges.push((**r).clone());
                    }
                    Value::Multirange(m) => {
                        elem_name = Some((m.elem, m.name.clone()));
                        ranges.extend(m.ranges.iter().cloned());
                    }
                    Value::Text(t) | Value::BpChar(t) => {
                        // Unknown literal against a statically range
                        // column cannot reach here (bind coerces), but
                        // a bare range_agg('[1,2)') parses as int4.
                        let r = super::ranges::parse_range(RangeElem::Int4, None, t)?;
                        elem_name = Some((RangeElem::Int4, None));
                        ranges.push(r);
                    }
                    other => {
                        return Err(exec_err(
                            "42883",
                            format!(
                                "function range_agg({}) does not exist",
                                other.type_name().to_lowercase()
                            ),
                        ));
                    }
                }
            }
            let (elem, mname) = elem_name.unwrap_or((RangeElem::Int4, None));
            Ok(Value::multirange(super::ranges::normalize_multi(
                elem, mname, ranges,
            )))
        }
        // v1.88: range_intersect_agg — the intersection of all input
        // ranges (or of all ranges in all input multiranges). Zero
        // rows yield NULL (PG has no initcond for it).
        AggFunc::RangeIntersectAgg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut acc: Option<MultiVal> = None;
            let mut single = true;
            for v in &vals {
                let m = match v {
                    Value::Range(r) => super::ranges::multi_from_range((**r).clone()),
                    Value::Multirange(m) => {
                        single = false;
                        (**m).clone()
                    }
                    other => {
                        return Err(exec_err(
                            "42883",
                            format!(
                                "function range_intersect_agg({}) does not exist",
                                other.type_name().to_lowercase()
                            ),
                        ));
                    }
                };
                acc = Some(match acc {
                    None => m,
                    Some(a) => super::ranges::multi_intersect(&a, &m),
                });
            }
            let acc = acc.unwrap();
            if single {
                // anyrange form: the result is a range (empty when the
                // intersection is empty).
                if acc.ranges.is_empty() {
                    // The elem survives in acc even with no ranges.
                    Ok(Value::range(super::ranges::empty_range(
                        acc.elem,
                        acc.name.clone(),
                    )))
                } else if acc.ranges.len() == 1 {
                    Ok(Value::range(acc.ranges[0].clone()))
                } else {
                    // Disjoint intersection pieces cannot arise from
                    // intersecting single ranges.
                    Ok(Value::multirange(acc))
                }
            } else {
                Ok(Value::multirange(acc))
            }
        }
        AggFunc::JsonbObjectAgg => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let mut pairs = Vec::with_capacity(vals.len());
            for (k, v) in vals.iter().zip(delims.iter()) {
                if *k == Value::Null {
                    return Err(exec_err("22004", "null value not allowed for object key"));
                }
                pairs.push((json_key_text(k)?, datum_to_jsonb(v)?));
            }
            Ok(Value::jsonb(jsonb_canon(JsonbVal::Object(pairs)).render()))
        }
    }
}

/// v1.96: does this statement call a user-defined aggregate
/// (CREATE AGGREGATE) anywhere a builtin aggregate could appear?
pub(crate) fn contains_user_agg(db: &crate::storage::Database, stmt: &SelectStmt) -> bool {
    if db.aggregates.is_empty() {
        return false;
    }
    let mut found = false;
    let mut walk = |e: &Expr| {
        expr_walk(e, &mut |x| {
            if let Expr::Func { name, .. } = x {
                let base = name.rsplit('.').next().unwrap_or(name);
                if db.aggregates.contains_key(name) || db.aggregates.contains_key(base) {
                    found = true;
                }
            }
        });
    };
    for i in &stmt.items {
        if let SelectItem::Expr { expr, .. } = i {
            walk(expr);
        }
    }
    if let Some(h) = &stmt.having {
        walk(h);
    }
    for o in &stmt.order_by {
        walk(&o.expr);
    }
    found
}

/// v1.96: fold a user-defined aggregate over the group's rows:
/// state starts at INITCOND (or NULL), each row feeds SFUNC(state,
/// arg); FINALFUNC (if any) produces the result.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_user_agg(
    q: &mut Q,
    outer: &[Scope],
    schema: &[QCol],
    rows: &[QRow],
    idxs: &[usize],
    name: &str,
    args: &[Expr],
    distinct: bool,
    filter: Option<&Expr>,
) -> Result<Value, ExecError> {
    let def = find_user_agg(&q.eng.db, name)
        .ok_or_else(|| exec_err("42883", format!("function {}() does not exist", name)))?;
    // EXECUTE privilege (aggregates share the function ACL namespace).
    {
        let eff: &str = q.priv_role_override.as_deref().unwrap_or(q.role);
        if eff != def.owner && !crate::storage::is_superuser_snap(&q.eng.db, eff, q.snap, q.own) {
            let privs = function_privs_for(&q.eng.db, eff, name, q.snap, q.own);
            if privs & crate::storage::PRIV_USAGE != crate::storage::PRIV_USAGE {
                return Err(exec_err(
                    "42501",
                    format!("permission denied for function {}", name),
                ));
            }
        }
    }
    // v2.41: multi-argument aggregates (PG19 CREATE AGGREGATE allows
    // any arity; the transition function receives state + all args).
    // A zero-arg aggregate is count-like `oldcnt(*)` — the parser
    // hands those as a single `*` column-free call with no args only
    // for builtins; user aggregates defined with `(*)` arrive with
    // arg_types ["*"] and one wildcard arg expression, handled by the
    // generic fold (its value is ignored by star sfuncs in practice
    // because the suite's oldcnt uses a non-strict counter sfunc —
    // see agg_transition's int4inc-style handling below).
    if args.is_empty() && !def.arg_types.iter().any(|a| a == "*") {
        return Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        ));
    }
    // v1.96: strictness of the transition function drives the
    // NULL-state fold (PG19 execNodeAgg): with a strict sfunc and no
    // INITCOND, the first non-null input becomes the state and null
    // inputs are skipped.
    let sfunc_base = def.sfunc.rsplit('.').next().unwrap_or(&def.sfunc);
    let sfunc_strict = matches!(
        sfunc_base,
        "int2pl"
            | "int4pl"
            | "int8pl"
            | "int2mi"
            | "int4mi"
            | "int8mi"
            | "int2mul"
            | "int4mul"
            | "int8mul"
            | "int2div"
            | "int4div"
            | "int8div"
            | "float4pl"
            | "float8pl"
            | "float4mi"
            | "float8mi"
            | "float4mul"
            | "float8mul"
            | "textcat"
            | "int4gt"
            | "int4lt"
            | "int4ge"
            | "int4le"
            | "int4eq"
            | "int4smaller"
            | "int4larger"
            | "int8smaller"
            | "int8larger"
    ) || q
        .eng
        .db
        .functions
        .get(&def.sfunc)
        .or_else(|| q.eng.db.functions.get(sfunc_base))
        .map(|fs| fs.iter().any(|f| f.strict))
        .unwrap_or(false);
    // v2.57: the INITCOND array element type. coltype_by_name has
    // no `[]` handling, so the old code fell back to Text for EVERY
    // array stype — an `int[]` state started life as a text[] empty
    // array and the transition lookup then failed with
    // `function tfp(text[], integer) does not exist`. Resolve the
    // element from the base type name; for a polymorphic stype
    // (anyarray & family) bind the element from the sfunc's
    // polymorphic parameters against the call arguments' static
    // types (PG19 resolves the transtype at parse time from the
    // aggregate's argument types).
    let state_array_elem: Option<crate::storage::ArrayElem> = {
        if def.stype.ends_with("[]") {
            let base = def.stype.trim_end_matches("[]").trim();
            crate::sql::coltype_by_name(base)
                .ok()
                .map(|ct| crate::storage::ArrayElem::of(&ct))
        } else if matches!(def.stype.as_str(), "anyarray" | "anycompatiblearray") {
            let base = def.sfunc.rsplit('.').next().unwrap_or(&def.sfunc);
            let defs = q
                .eng
                .db
                .functions
                .get(&def.sfunc)
                .or_else(|| q.eng.db.functions.get(base));
            let real_args: Vec<&Expr> = args
                .iter()
                .filter(|a| {
                    !matches!(a, Expr::Func { name: mn, args: margs } if mn == "__agg_star" && margs.is_empty())
                })
                .collect();
            let mut found: Option<crate::storage::ArrayElem> = None;
            if let Some(defs) = defs {
                if let Some(fdef) = defs
                    .iter()
                    .find(|f| !f.is_procedure && f.arg_types.len() == real_args.len() + 1)
                {
                    let mut schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
                    schemas.push(schema);
                    for (i, praw) in fdef.arg_types.iter().enumerate().skip(1) {
                        if found.is_some() {
                            break;
                        }
                        let p = praw
                            .trim()
                            .trim_start_matches("variadic ")
                            .to_ascii_lowercase();
                        if !p.starts_with("any") {
                            continue;
                        }
                        if let Ok(ct) = expr_type(
                            q.eng,
                            q.snap,
                            q.own,
                            q.session,
                            &schemas,
                            &[],
                            &[],
                            real_args[i - 1],
                        ) {
                            found = Some(match ct {
                                crate::sql::ColType::Array(e)
                                    if p == "anyelement"
                                        || p == "anycompatible"
                                        || p == "anynonarray"
                                        || p == "anycompatiblenonarray" =>
                                {
                                    // An array-typed argument bound to
                                    // an element pseudo: the state is
                                    // an array OF that array type —
                                    // PG flattens, so keep its element.
                                    e
                                }
                                crate::sql::ColType::Array(e) => e,
                                other => crate::storage::ArrayElem::of(&other),
                            });
                        }
                    }
                }
            }
            // v2.57: a BUILTIN sfunc (array_larger & family) has no
            // FuncDef to bind from; the state element is the
            // aggregate argument's own element type (PG19 resolves
            // the transtype from the call's argument types).
            if found.is_none() {
                let mut schemas: Vec<&[QCol]> = outer.iter().map(|s| s.schema).collect();
                schemas.push(schema);
                if let Some(a0) = real_args.first() {
                    if let Ok(ct) =
                        expr_type(q.eng, q.snap, q.own, q.session, &schemas, &[], &[], a0)
                    {
                        found = Some(match ct {
                            crate::sql::ColType::Array(e) => e,
                            other => crate::storage::ArrayElem::of(&other),
                        });
                    }
                }
            }
            found
        } else {
            None
        }
    };
    let stype_is_array = def.stype.ends_with("[]")
        || matches!(def.stype.as_str(), "anyarray" | "anycompatiblearray");
    let mut state: Value = match &def.initcond {
        Some(ic) => {
            // v2.41: an array-typed INITCOND is the array's text
            // input form ('{}'), not an expression (aggfns'
            // `initcond = '{}'` died in the expression parser).
            // v2.57: a polymorphic array stype takes the same path —
            // its INITCOND text is parsed with the element type
            // resolved above instead of dying in the expression
            // parser on '{' (myaggp20a/b's 42601).
            if stype_is_array && ic.trim_start().starts_with('{') {
                let elem = state_array_elem.unwrap_or(crate::storage::ArrayElem::Text);
                let av = parse_array_literal(ic, elem)?;
                let v = Value::Array(Box::new(av));
                coerce_to_type_name(q, &v, &def.stype).unwrap_or(v)
            } else {
                let e = crate::sql::parse_expr_str(ic)
                    .map_err(|se| exec_err("42601", se.message.clone()))?;
                let v = eval_expr(q, outer, &e)?;
                coerce_to_type_name(q, &v, &def.stype).unwrap_or(v)
            }
        }
        None => Value::Null,
    };
    // v2.41: FILTER gates input rows; DISTINCT dedupes input rows
    // (the full argument tuple) before the fold, like nodeAgg.c.
    // PG19's strict-sfunc first-input adoption applies only while
    // the state is still the INITIAL null (no INITCOND and no
    // transition has run): once a transition returns NULL, a strict
    // sfunc is simply never called again (balk's contract).
    let mut pristine = def.initcond.is_none();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for &i in idxs {
        let frame = Scope {
            schema,
            row: &rows[i].cells,
            prov: None,
        };
        let scopes_storage: Vec<Scope>;
        let scopes: &[Scope] = if outer.is_empty() {
            std::slice::from_ref(&frame)
        } else {
            let mut buf: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            buf.extend_from_slice(outer);
            buf.push(frame);
            scopes_storage = buf;
            &scopes_storage
        };
        if let Some(f) = filter {
            if !check_bool(eval_expr(q, scopes, f)?, "FILTER")? {
                continue;
            }
        }
        // Evaluate the argument tuple for this row. A VARIADIC call
        // (`least_agg(variadic array[...])`) arrives as one marker
        // arg; its array value is the single sfunc argument. A
        // `__agg_star` marker (`agg(*)`) contributes no values: the
        // transition runs on the state alone, once per row.
        let mut vals: Vec<Value> = Vec::with_capacity(args.len());
        for a in args {
            if let Expr::Func {
                name: mn,
                args: margs,
            } = a
            {
                if mn == "__agg_star" && margs.is_empty() {
                    continue;
                }
            }
            if let Expr::Func {
                name: mn,
                args: margs,
            } = a
            {
                if mn == "__variadic" && margs.len() == 1 {
                    vals.push(eval_expr(q, scopes, &margs[0])?);
                    continue;
                }
            }
            vals.push(eval_expr(q, scopes, a)?);
        }
        if distinct {
            let mut k: Vec<u8> = Vec::new();
            for v in &vals {
                value_key(v, &mut k);
            }
            if seen.contains(&k) {
                continue;
            }
            seen.push(k);
        }
        if sfunc_strict {
            if vals.iter().any(|v| *v == Value::Null) {
                continue;
            }
            if state == Value::Null {
                // Strict sfunc + NULL initial state: PG19 adopts the
                // first non-null input as the state — only while the
                // state is pristine, and only meaningful for the
                // single-argument form (stype == arg type).
                if pristine && vals.len() == 1 {
                    state = coerce_to_type_name(q, &vals[0], &def.stype).unwrap_or(vals[0].clone());
                    pristine = false;
                }
                continue;
            }
        }
        state = agg_transition_multi(q, scopes, &def, state, &vals)?;
        pristine = false;
    }
    if let Some(ff) = &def.finalfunc {
        let call = Expr::Func {
            name: ff.clone(),
            args: vec![value_literal_expr(&state)],
        };
        return eval_expr(q, outer, &call);
    }
    Ok(state)
}

/// Bolt: incremental fold state for a user aggregate over
/// pre-evaluated argument tuples, split out of `eval_user_agg_values`
/// so the window cumulative fast path (`window.rs`'s `WindowFunc::User`
/// arm) can keep one running `UserAggFold` per partition and feed it
/// only the rows newly entering a growing frame, instead of
/// re-building and re-folding the whole frame prefix — including a
/// fresh INITCOND parse — on every output row.
pub(crate) struct UserAggFold {
    sfunc_strict: bool,
    /// v2.59: a (*) aggregate's transition runs on the state alone,
    /// once per row — the gathered argument values are dummies.
    star: bool,
    state: Value,
    pristine: bool,
}

impl UserAggFold {
    pub(crate) fn new(q: &mut Q, def: &crate::storage::AggDef) -> Result<Self, ExecError> {
        let sfunc_base = def.sfunc.rsplit('.').next().unwrap_or(&def.sfunc);
        let sfunc_strict = q
            .eng
            .db
            .functions
            .get(&def.sfunc)
            .or_else(|| q.eng.db.functions.get(sfunc_base))
            .map(|defs| defs.iter().filter(|d| !d.is_procedure).any(|d| d.strict))
            .unwrap_or(false);
        let stype_is_array = def.stype.ends_with("[]")
            || matches!(def.stype.as_str(), "anyarray" | "anycompatiblearray");
        let state: Value = match &def.initcond {
            Some(ic) => {
                if stype_is_array && ic.trim_start().starts_with('{') {
                    let av = parse_array_literal(ic, crate::storage::ArrayElem::Text)?;
                    let v = Value::Array(Box::new(av));
                    coerce_to_type_name(q, &v, &def.stype).unwrap_or(v)
                } else {
                    let e = crate::sql::parse_expr_str(ic)
                        .map_err(|se| exec_err("42601", se.message.clone()))?;
                    let v = eval_expr(q, &[], &e)?;
                    coerce_to_type_name(q, &v, &def.stype).unwrap_or(v)
                }
            }
            None => Value::Null,
        };
        let pristine = def.initcond.is_none();
        let star = def.arg_types.iter().all(|a| a == "*") && !def.arg_types.is_empty();
        Ok(Self {
            sfunc_strict,
            star,
            state,
            pristine,
        })
    }

    /// The values `distinct` dedup should key off (the star-adjusted
    /// tuple, same as the transition itself sees).
    pub(crate) fn dedup_key_vals<'a>(&self, vals: &'a [Value]) -> &'a [Value] {
        if self.star { &[] } else { vals }
    }

    pub(crate) fn step(
        &mut self,
        q: &mut Q,
        def: &crate::storage::AggDef,
        vals: &[Value],
    ) -> Result<(), ExecError> {
        let vals: &[Value] = self.dedup_key_vals(vals);
        if self.sfunc_strict {
            if vals.iter().any(|v| *v == Value::Null) {
                return Ok(());
            }
            if self.state == Value::Null {
                if self.pristine && vals.len() == 1 {
                    self.state =
                        coerce_to_type_name(q, &vals[0], &def.stype).unwrap_or(vals[0].clone());
                    self.pristine = false;
                }
                return Ok(());
            }
        }
        let cur = std::mem::replace(&mut self.state, Value::Null);
        self.state = agg_transition_multi(q, &[], def, cur, vals)?;
        self.pristine = false;
        Ok(())
    }

    pub(crate) fn finalize(
        &self,
        q: &mut Q,
        def: &crate::storage::AggDef,
    ) -> Result<Value, ExecError> {
        if let Some(ff) = &def.finalfunc {
            let call = Expr::Func {
                name: ff.clone(),
                args: vec![value_literal_expr(&self.state)],
            };
            return eval_expr(q, &[], &call);
        }
        Ok(self.state.clone())
    }
}

/// v2.59: fold a user aggregate over PRE-EVALUATED argument tuples
/// (the window path: WindowInput already evaluated every row's
/// arguments). Mirrors eval_user_agg's fold semantics — INITCOND,
/// strict-sfunc NULL skipping with pristine first-input adoption,
/// DISTINCT dedupe, FINALFUNC — without re-evaluating expressions.
pub(crate) fn eval_user_agg_values(
    q: &mut Q,
    name: &str,
    tuples: &[Vec<Value>],
    distinct: bool,
) -> Result<Value, ExecError> {
    let def = find_user_agg(&q.eng.db, name)
        .ok_or_else(|| exec_err("42883", format!("function {}() does not exist", name)))?;
    let mut fold = UserAggFold::new(q, &def)?;
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for vals in tuples {
        if distinct {
            let mut k: Vec<u8> = Vec::new();
            for v in fold.dedup_key_vals(vals) {
                value_key(v, &mut k);
            }
            if seen.contains(&k) {
                continue;
            }
            seen.push(k);
        }
        fold.step(q, &def, vals)?;
    }
    fold.finalize(q, &def)
}

/// One transition step: SFUNC(state, value). Known builtin transition
/// functions (int4pl & friends) are evaluated arithmetically; user
/// functions go through the normal call path.
pub(crate) fn agg_transition(
    q: &mut Q,
    scopes: &[Scope],
    sfunc: &str,
    stype: &str,
    state: Value,
    v: Value,
) -> Result<Value, ExecError> {
    let base = sfunc.rsplit('.').next().unwrap_or(sfunc);
    // PG19 int4_sum/int8_sum are non-strict: NULL inputs are skipped,
    // NULL state acts as identity.
    if base == "int4_sum" || base == "int8_sum" || base == "int2_sum" {
        if v == Value::Null {
            return Ok(state);
        }
        let vi = value_as_i64(&v).unwrap_or(0);
        let si = value_as_i64(&state).unwrap_or(0);
        return Ok(Value::BigInt(si + vi));
    }
    // Strict scalar transitions: any NULL input yields NULL (PG
    // strictness), EXCEPT that numeric sum-style user sfuncs in the
    // suite rely on int4pl over non-null inputs only.
    // v2.41: the shortcut applies only to builtin transitions — a
    // user-defined sfunc may be non-strict and handle a NULL state
    // itself (aggregates.sql's avg_transfn does exactly that; the
    // shortcut made every such aggregate fold to NULL).
    let is_user_sfunc =
        q.eng.db.functions.contains_key(sfunc) || q.eng.db.functions.contains_key(base);
    // v2.57: array_append/array_prepend/array_cat are non-strict in
    // PG19 (a NULL array acts as an empty array), so the strict
    // shortcut must not swallow their transitions — a NULL initial
    // state is exactly how an append-accumulating aggregate starts.
    let null_array_ok = matches!(base, "array_append" | "array_prepend" | "array_cat");
    if !is_user_sfunc && !null_array_ok && (state == Value::Null || v == Value::Null) {
        return Ok(Value::Null);
    }
    match base {
        "int4pl" | "int2pl" | "int8pl" => {
            let a = value_as_i64(&state).unwrap_or(0);
            let b = value_as_i64(&v).unwrap_or(0);
            let r = a + b;
            return Ok(if stype == "int8" || stype == "bigint" {
                Value::BigInt(r)
            } else {
                Value::Int(r)
            });
        }
        "int4mi" | "int2mi" | "int8mi" => {
            let a = value_as_i64(&state).unwrap_or(0);
            let b = value_as_i64(&v).unwrap_or(0);
            return Ok(Value::Int(a - b));
        }
        "int4mul" | "int2mul" | "int8mul" => {
            let a = value_as_i64(&state).unwrap_or(0);
            let b = value_as_i64(&v).unwrap_or(0);
            return Ok(Value::BigInt(a * b));
        }
        _ => {}
    }
    // v2.41: PG19 int*_avg_accum (numeric.c): state int8[]
    // {count, sum}; non-strict — a NULL state initializes, a NULL
    // input is skipped (nodeAgg still calls it for avg aggregates
    // because the sfunc is not strict).
    if matches!(base, "int2_avg_accum" | "int4_avg_accum" | "int8_avg_accum") {
        if v == Value::Null {
            return Ok(state);
        }
        let (count, sum) = match &state {
            Value::Array(a) if a.elems.len() == 2 => (
                value_as_i64(&a.elems[0]).unwrap_or(0),
                value_as_i64(&a.elems[1]).unwrap_or(0),
            ),
            _ => (0, 0),
        };
        let vi = value_as_i64(&v).ok_or_else(|| {
            exec_err(
                "42883",
                format!(
                    "function {}(bigint[], {}) does not exist",
                    base,
                    v.type_name()
                ),
            )
        })?;
        return Ok(Value::Array(Box::new(ArrayVal {
            elem: ArrayElem::BigInt,
            dims: vec![2],
            lower: vec![1],
            elems: vec![Value::BigInt(count + 1), Value::BigInt(sum + vi)],
        })));
    }
    // v2.57: as in agg_transition_multi, a pseudo-typed stype is
    // not a CastNamed target (42704).
    let pseudo_stype = stype.trim().to_ascii_lowercase().starts_with("any");
    let state_expr = match &state {
        Value::Array(av) if av.elems.is_empty() && !pseudo_stype => Expr::CastNamed {
            expr: Box::new(value_literal_expr(&state)),
            name: stype.to_string(),
        },
        _ => value_literal_expr(&state),
    };
    let call = Expr::Func {
        name: sfunc.to_string(),
        args: vec![state_expr, value_literal_expr(&v)],
    };
    // v2.41: same plan-fold memo address-reuse hazard as in
    // agg_transition_multi — evict before evaluating.
    q.plan_fold_memo
        .borrow_mut()
        .remove(&(&call as *const Expr));
    eval_expr(q, scopes, &call)
}

/// v2.41: one transition step for a possibly multi-argument user
/// aggregate: SFUNC(state, arg1, ..., argN). The single-argument form
/// keeps the historical `agg_transition` fast paths.
pub(crate) fn agg_transition_multi(
    q: &mut Q,
    scopes: &[Scope],
    def: &crate::storage::AggDef,
    state: Value,
    vals: &[Value],
) -> Result<Value, ExecError> {
    // v2.41: a user-defined transition function is called directly
    // with the raw values — the literal-reconstruction path below
    // cannot carry composite/array state faithfully (empty arrays
    // have no inferable type, records degrade). Builtin sfuncs keep
    // the synthesized-call path.
    {
        let base = def.sfunc.rsplit('.').next().unwrap_or(&def.sfunc);
        let defs = q
            .eng
            .db
            .functions
            .get(&def.sfunc)
            .or_else(|| q.eng.db.functions.get(base));
        if let Some(defs) = defs {
            if let Some(fdef) = defs
                .iter()
                .find(|f| !f.is_procedure && f.arg_types.len() == vals.len() + 1)
            {
                let fdef = fdef.clone();
                let mut raw: Vec<Value> = Vec::with_capacity(vals.len() + 1);
                raw.push(state);
                raw.extend(vals.iter().cloned());
                let colls: Vec<Option<String>> = vec![None; raw.len()];
                // v2.57: PG19 resolves a polymorphic sfunc's types
                // at parse time from the aggregate's declared stype
                // and argument types, so a NULL initial state still
                // has a known type. The value-only binding gate in
                // call_user_function cannot see that; supply statics
                // for the NULL positions (state from def.stype —
                // a polymorphic array stype takes its element from
                // the first input value — inputs from their values).
                let statics: Vec<Option<ColType>> = raw
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        if *v != Value::Null {
                            // v2.57: a concrete row value is a
                            // TYPED datum (its own type), never an
                            // unknown literal — mark it so the
                            // binding gate's unknown-literal rule
                            // does not misread text inputs.
                            return Some(v.col_type());
                        }
                        if i == 0 {
                            let st = def.stype.trim();
                            if let Some(base) = st.strip_suffix("[]") {
                                return crate::sql::coltype_by_name(base.trim())
                                    .ok()
                                    .map(|ct| ColType::Array(crate::storage::ArrayElem::of(&ct)));
                            }
                            if matches!(st, "anyarray" | "anycompatiblearray") {
                                return vals.first().map(|v0| {
                                    ColType::Array(crate::storage::ArrayElem::of(&v0.col_type()))
                                });
                            }
                            return crate::sql::coltype_by_name(st).ok();
                        }
                        None
                    })
                    .collect();
                return call_user_function(q, scopes, &fdef, &raw, &colls, &statics);
            }
        }
    }
    if vals.len() == 1 {
        return agg_transition(q, scopes, &def.sfunc, &def.stype, state, vals[0].clone());
    }
    // v2.41: an empty-array state needs its declared type attached
    // (a bare ARRAY[] literal has no inferable element type, 42P08).
    // v2.57: a pseudo-typed stype (anyarray & family) is not a cast
    // target — naming it in a CastNamed raises 42704. The literal
    // already carries the state's element type via
    // value_literal_expr's empty-array cast.
    let pseudo_stype = def.stype.trim().to_ascii_lowercase().starts_with("any");
    let state_expr = match &state {
        Value::Array(av) if av.elems.is_empty() && !pseudo_stype => Expr::CastNamed {
            expr: Box::new(value_literal_expr(&state)),
            name: def.stype.clone(),
        },
        _ => value_literal_expr(&state),
    };
    let mut call_args = vec![state_expr];
    for v in vals {
        call_args.push(value_literal_expr(v));
    }
    let call = Expr::Func {
        name: def.sfunc.clone(),
        args: call_args,
    };
    // v2.41: the plan-fold memo is keyed by node POINTER and assumes
    // plan-owned AST nodes; this synthesized call node is a stack
    // temporary whose address is reused every fold iteration, so a
    // previous iteration's folded result would be returned for
    // different arguments (sum2 folded one row, then replayed it).
    // Evict any entry for this address before evaluating.
    q.plan_fold_memo
        .borrow_mut()
        .remove(&(&call as *const Expr));
    eval_expr(q, scopes, &call)
}

pub(crate) fn value_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) | Value::BigInt(i) => Some(*i),
        Value::SmallInt(i) => Some(*i as i64),
        _ => None,
    }
}

/// Reify a scalar value as a literal expression (for synthesized
/// function calls in aggregate transitions).
pub(crate) fn value_literal_expr(v: &Value) -> Expr {
    use crate::sql::Literal;
    // v2.41: composite/array/numeric values get structural literals
    // (previously they degraded to NULL, silently nulling every
    // user-aggregate transition whose state or input was not a
    // scalar — aggfns' aggtype[] state was the visible case).
    match v {
        // v2.57: an EMPTY array literalized as a bare ARRAY[] ctor
        // loses its element type and dies 42P08 "cannot determine
        // type of empty array" wherever it lands (a polymorphic
        // aggregate's initial state fed to its sfunc/finalfunc was
        // the visible case: myaggn06a/08a/09a). Carry the type with
        // a cast, which cast_empty_array_ctor resolves statically.
        Value::Array(av) if av.elems.is_empty() => {
            return Expr::Cast {
                expr: Box::new(Expr::ArrayCtor {
                    elems: Vec::new(),
                    nested: false,
                }),
                to: ColType::Array(av.elem),
                written: None,
                ts_typmod: None,
            };
        }
        Value::Array(av) if av.dims.len() <= 1 => {
            return Expr::ArrayCtor {
                elems: av.elems.iter().map(value_literal_expr).collect(),
                nested: false,
            };
        }
        Value::Record(fields) => {
            return Expr::Row(
                fields
                    .iter()
                    .map(|(_, fv)| value_literal_expr(fv))
                    .collect(),
            );
        }
        // v2.45: a bpchar value literalizes as a bpchar cast of its
        // padded text (see subst_params): plain text would lose
        // bpchar comparison semantics for record fields / params.
        Value::BpChar(s) => {
            return Expr::Cast {
                expr: Box::new(Expr::Literal(Literal::Text(s.clone()))),
                to: ColType::Char(None),
                written: None,
                ts_typmod: None,
            };
        }
        _ => {}
    }
    let lit = match v {
        Value::Null => Literal::Null,
        Value::Int(i) | Value::BigInt(i) => Literal::Int(*i),
        Value::SmallInt(i) => Literal::Int(*i as i64),
        Value::Bool(b) => Literal::Bool(*b),
        Value::Text(s) | Value::BpChar(s) => Literal::Text(s.clone()),
        Value::Float(f) => Literal::Float(*f),
        Value::Float4(f) => Literal::Real(*f),
        Value::Numeric(n) => Literal::Numeric(n.clone()),
        Value::Bytea(b) => Literal::Bytea(b.clone()),
        // Remaining types ride as their text form; the receiving
        // call's argument coercion parses it back to the declared
        // type (the pre-v2.41 behavior for these was a NULL).
        other => match other.to_text() {
            Some(s) => Literal::Text(s.into()),
            None => Literal::Null,
        },
    };
    Expr::Literal(lit)
}
