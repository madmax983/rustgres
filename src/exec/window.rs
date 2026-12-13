// v1.78 mechanical split: moved verbatim from src/exec.rs (27570-29283).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

/// v0.10: validate every window function at this query level: arity,
/// no nested windows, no window inside an aggregate argument, and
/// frame discipline.
pub(crate) fn validate_windows(stmt: &SelectStmt) -> Result<(), ExecError> {
    for item in &stmt.items {
        if let SelectItem::Expr { expr, .. } = item {
            validate_window_expr(expr, false)?;
        }
    }
    for o in &stmt.order_by {
        validate_window_expr(&o.expr, false)?;
    }
    // v0.52: DISTINCT ON expressions may contain windows.
    for e in &stmt.distinct_on {
        validate_window_expr(e, false)?;
    }
    Ok(())
}

/// v0.10: `in_window` tracks whether we are inside a window's input
/// expressions (nested windows are forbidden); `in_agg` tracks
/// aggregate arguments (windows are forbidden there).
pub(crate) fn validate_window_expr(e: &Expr, in_agg: bool) -> Result<(), ExecError> {
    match e {
        // v2.47: WHERE CURRENT OF carries nothing to validate.
        Expr::CurrentOf(_) => Ok(()),
        Expr::Window {
            func,
            args,
            distinct,
            partition_by,
            order_by,
            frame,
            null_treatment,
            ..
        } => {
            if in_agg {
                return Err(exec_err(
                    "42803",
                    "window functions are not allowed in aggregate arguments",
                ));
            }
            check_window_arity(func, args.len())?;
            if *distinct {
                // v0.92: PG19 parse_func.c message, verbatim.
                return Err(exec_err(
                    "0A000",
                    "DISTINCT is not implemented for window functions",
                ));
            }
            // v2.39: PG19 nodeWindowAgg.c
            // WinCheckAndInitializeNullTreatment — only lead/lag/
            // first_value/last_value/nth_value accept a null
            // treatment clause; any other window function (including
            // an explicit RESPECT NULLS) is 0A000 at execution.
            if *null_treatment != NullTreatment::Unspecified
                && !matches!(
                    func,
                    WindowFunc::Lag
                        | WindowFunc::Lead
                        | WindowFunc::FirstValue
                        | WindowFunc::LastValue
                        | WindowFunc::NthValue
                )
            {
                return Err(exec_err(
                    "0A000",
                    format!(
                        "function {} does not allow RESPECT/IGNORE NULLS",
                        window_func_name(func)
                    ),
                ));
            }
            // v2.39: PG19 parse_clause.c transformFrameOffset +
            // checkExprIsVarFree — frame offset expressions must not
            // contain variables of this query level (42P10), nor
            // aggregates or window functions.
            for (bound, is_start) in frame_bounds(frame) {
                let mode = frame_mode_name(frame);
                if expr_has_level_var(bound) {
                    return Err(exec_err(
                        "42P10",
                        format!("argument of {} must not contain variables", mode),
                    ));
                }
                if contains_agg(bound) {
                    return Err(exec_err(
                        "42803",
                        format!("aggregate functions are not allowed in {}", mode),
                    ));
                }
                if contains_window(bound) {
                    return Err(exec_err(
                        "42803",
                        format!("window functions are not allowed in {}", mode),
                    ));
                }
                let _ = is_start;
            }
            for a in args {
                if contains_window(a) {
                    return Err(exec_err("42803", "window functions cannot be nested"));
                }
                validate_window_expr(a, false)?;
            }
            for p in partition_by {
                if contains_window(p) {
                    return Err(exec_err("42803", "window functions cannot be nested"));
                }
                validate_window_expr(p, false)?;
            }
            for o in order_by {
                if contains_window(&o.expr) {
                    return Err(exec_err("42803", "window functions cannot be nested"));
                }
                validate_window_expr(&o.expr, false)?;
            }
            check_window_frame(frame, order_by.len())?;
            // Frame bounds must be constant.
            Ok(())
        }
        Expr::Agg {
            arg,
            arg2,
            agg_order_by,
            filter,
            ..
        } => {
            if let Some(a) = arg {
                validate_window_expr(a, true)?;
            }
            if let Some(a) = arg2 {
                validate_window_expr(a, true)?;
            }
            // v0.92: the in-aggregate ORDER BY expressions are
            // per-row inputs like the arguments.
            for o in agg_order_by {
                validate_window_expr(&o.expr, true)?;
            }
            // v1.29: PG19 parse_agg.c / parse_func.c reject aggregates,
            // window functions, and set-returning functions directly
            // inside FILTER (the kind name in all three messages is
            // "FILTER"). Subqueries are their own level: `contains_agg`
            // / `contains_window` do not descend into them.
            if let Some(f) = filter {
                // v1.29: PG19 parse_agg.c likewise rejects GROUPING in
                // FILTER (kind name "FILTER"); checked before the
                // aggregate check because `contains_agg` deliberately
                // treats grouping() as an aggregate (v0.80).
                if contains_grouping(f) {
                    return Err(exec_err(
                        "42803",
                        "grouping operations are not allowed in FILTER",
                    ));
                }
                if contains_agg(f) {
                    return Err(exec_err(
                        "42803",
                        "aggregate functions are not allowed in FILTER",
                    ));
                }
                if contains_window(f) {
                    return Err(exec_err(
                        "42803",
                        "window functions are not allowed in FILTER",
                    ));
                }
                let mut srf = false;
                expr_walk(f, &mut |x| {
                    if let Expr::Func { name, .. } = x {
                        if is_builtin_srf(name) {
                            srf = true;
                        }
                    }
                });
                if srf {
                    return Err(exec_err(
                        "0A000",
                        "set-returning functions are not allowed in FILTER",
                    ));
                }
                // No aggregates, windows, or SRFs can remain; validate
                // the filter's contents like any other per-row input.
                validate_window_expr(f, true)?;
            }
            Ok(())
        }
        // v1.30: ordered-set aggregate — direct args, WITHIN GROUP
        // sort keys, and FILTER are aggregate inputs: windows are
        // forbidden there (PG19 parse_agg.c), mirroring the Agg arm.
        Expr::WithinGroup {
            direct_args,
            within_order_by,
            filter,
            ..
        } => {
            for a in direct_args {
                validate_window_expr(a, true)?;
            }
            for o in within_order_by {
                validate_window_expr(&o.expr, true)?;
            }
            if let Some(f) = filter {
                if contains_grouping(f) {
                    return Err(exec_err(
                        "42803",
                        "grouping operations are not allowed in FILTER",
                    ));
                }
                if contains_agg(f) {
                    return Err(exec_err(
                        "42803",
                        "aggregate functions are not allowed in FILTER",
                    ));
                }
                if contains_window(f) {
                    return Err(exec_err(
                        "42803",
                        "window functions are not allowed in FILTER",
                    ));
                }
                let mut srf = false;
                expr_walk(f, &mut |x| {
                    if let Expr::Func { name, .. } = x {
                        if is_builtin_srf(name) {
                            srf = true;
                        }
                    }
                });
                if srf {
                    return Err(exec_err(
                        "0A000",
                        "set-returning functions are not allowed in FILTER",
                    ));
                }
                validate_window_expr(f, true)?;
            }
            Ok(())
        }
        Expr::Arith { left, right, .. }
        | Expr::And(left, right)
        | Expr::Or(left, right)
        | Expr::JsonOp { left, right, .. }
        | Expr::Concat(left, right) => {
            validate_window_expr(left, in_agg)?;
            validate_window_expr(right, in_agg)
        }
        // v0.95: named args are transparent to inspection.
        Expr::NamedArg { expr, .. } => validate_window_expr(expr, in_agg),
        // v2.21: collation wrappers are transparent to validation.
        Expr::Collate { expr, .. } | Expr::CollationFor { expr } => {
            validate_window_expr(expr, in_agg)
        }
        Expr::Cmp { left, right, .. } => {
            validate_window_expr(left, in_agg)?;
            validate_window_expr(right, in_agg)
        }
        // v0.81: composite expressions — validate sub-expressions.
        Expr::CastNamed { expr, .. } | Expr::FieldAccess { expr, .. } => {
            validate_window_expr(expr, in_agg)
        }
        Expr::Row(elems) => {
            for e in elems {
                validate_window_expr(e, in_agg)?;
            }
            Ok(())
        }
        Expr::Like { expr, pattern, .. } => {
            validate_window_expr(expr, in_agg)?;
            validate_window_expr(pattern, in_agg)
        }
        // v0.68: regex match, like LIKE.
        Expr::Regex { expr, pattern, .. } => {
            validate_window_expr(expr, in_agg)?;
            validate_window_expr(pattern, in_agg)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_window_expr(expr, in_agg)?;
            validate_window_expr(low, in_agg)?;
            validate_window_expr(high, in_agg)
        }
        Expr::Not(x)
        | Expr::BitNot(x)
        | Expr::Neg(x)
        | Expr::IsNull { expr: x, .. }
        | Expr::IsBool { expr: x, .. } => validate_window_expr(x, in_agg),
        // v0.79: array constructors/subscripts/slices propagate the
        // nesting rules into their operands.
        Expr::ArrayCtor { elems, .. } => {
            for e in elems {
                validate_window_expr(e, in_agg)?;
            }
            Ok(())
        }
        Expr::Subscript { array, indices } => {
            validate_window_expr(array, in_agg)?;
            for i in indices {
                validate_window_expr(i, in_agg)?;
            }
            Ok(())
        }
        Expr::Slice { array, bounds } => {
            validate_window_expr(array, in_agg)?;
            for (l, u) in bounds {
                if let Some(l) = l {
                    validate_window_expr(l, in_agg)?;
                }
                if let Some(u) = u {
                    validate_window_expr(u, in_agg)?;
                }
            }
            Ok(())
        }
        // v0.55: windows may appear in any CASE arm (a CASE is not a
        // window boundary); nesting rules propagate unchanged.
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                validate_window_expr(o, in_agg)?;
            }
            for (k, r) in whens {
                validate_window_expr(k, in_agg)?;
                validate_window_expr(r, in_agg)?;
            }
            if let Some(e) = else_ {
                validate_window_expr(e, in_agg)?;
            }
            Ok(())
        }
        Expr::IsDistinctFrom { left, right, .. } => {
            validate_window_expr(left, in_agg)?;
            validate_window_expr(right, in_agg)
        }
        Expr::Cast { expr, .. } => validate_window_expr(expr, in_agg),
        // v1.86: AT TIME ZONE.
        Expr::AtTimeZone { expr, zone } => {
            validate_window_expr(expr, in_agg)?;
            if let Some(z) = zone {
                validate_window_expr(z, in_agg)?;
            }
            Ok(())
        }
        Expr::Func { args, .. } => {
            for a in args {
                validate_window_expr(a, in_agg)?;
            }
            Ok(())
        }
        Expr::Extract { from, .. } => validate_window_expr(from, in_agg),
        Expr::InSub { expr, .. } => validate_window_expr(expr, in_agg),
        // v0.87: quantified comparison and user operator.
        Expr::Quantified { left, .. } => validate_window_expr(left, in_agg),
        Expr::UserOp { left, right, .. } => {
            validate_window_expr(left, in_agg)?;
            validate_window_expr(right, in_agg)
        }
        Expr::Column { .. }
        | Expr::ResolvedCol { .. }
        | Expr::WholeRow { .. }
        | Expr::Literal(_)
        | Expr::Param(_)
        | Expr::ScalarSub(_)
        | Expr::JsonArraySubq { .. }
        | Expr::ArraySubquery(_)
        | Expr::Exists { .. } => Ok(()),
    }
}

/// v0.10: argument counts per window function (Postgres arities).
pub(crate) fn check_window_arity(func: &WindowFunc, n: usize) -> Result<(), ExecError> {
    let ok = match func {
        WindowFunc::RowNumber
        | WindowFunc::Rank
        | WindowFunc::DenseRank
        | WindowFunc::PercentRank
        | WindowFunc::CumeDist => n == 0,
        WindowFunc::Ntile => n == 1,
        WindowFunc::Lag | WindowFunc::Lead => n >= 1 && n <= 3,
        WindowFunc::FirstValue | WindowFunc::LastValue => n == 1,
        WindowFunc::NthValue => n == 2,
        WindowFunc::Agg(f) => check_agg_window_arity(f, n),
        // v2.59: user aggregates take their declared arity, checked
        // against the registry at execution.
        WindowFunc::User(_) => true,
    };
    if !ok {
        return Err(exec_err(
            "42883",
            format!("wrong number of arguments to window function (got {})", n),
        ));
    }
    Ok(())
}

/// v0.10: aggregate arities when used as window functions.
pub(crate) fn check_agg_window_arity(f: &AggFunc, n: usize) -> bool {
    match f {
        AggFunc::Count => n <= 1,
        AggFunc::Sum
        | AggFunc::Avg
        | AggFunc::Min
        | AggFunc::Max
        | AggFunc::BoolAnd
        | AggFunc::BitAnd
        | AggFunc::BitOr
        | AggFunc::BitXor
        | AggFunc::VarianceSamp
        | AggFunc::VariancePop
        | AggFunc::StddevSamp
        | AggFunc::StddevPop
        | AggFunc::BoolOr
        | AggFunc::AnyValue
        | AggFunc::ArrayAgg => n == 1,
        // v2.41: regression aggregates take (Y, X) as window funcs too.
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
        | AggFunc::CovarSamp => n == 2,
        AggFunc::StringAgg => false,
        // v1.84: json_agg/jsonb_agg are window-capable in PG19;
        // the object aggregates need a second value stream the
        // window machinery does not carry (StringAgg precedent).
        AggFunc::JsonAgg | AggFunc::JsonbAgg => n == 1,
        // v2.42: xmlagg is window-capable in PG19.
        AggFunc::XmlAgg => n == 1,
        AggFunc::JsonObjectAgg | AggFunc::JsonbObjectAgg => false,
        // v1.90: PG19 supports both SQL/JSON constructor aggregates
        // as window functions.
        AggFunc::JsonArrayAgg => n == 1,
        AggFunc::JsonObjectAggSql => n == 2,
        // v1.88: PG19 allows range_agg / range_intersect_agg as window
        // aggregates.
        AggFunc::RangeAgg | AggFunc::RangeIntersectAgg => n == 1,
    }
}

/// v0.10: frame discipline (Postgres restrictions).
pub(crate) fn check_window_frame(frame: &WindowFrame, order_len: usize) -> Result<(), ExecError> {
    match frame {
        WindowFrame::Default => Ok(()),
        WindowFrame::Rows { .. } => Ok(()),
        WindowFrame::Range { start, end } => {
            if has_offset_bound(start) || has_offset_bound(end) {
                if order_len != 1 {
                    return Err(exec_err(
                        "0A000",
                        "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY expression",
                    ));
                }
            }
            Ok(())
        }
        // v1.31: PG19 parse_clause.c, verbatim — "Per spec, GROUPS mode
        // requires an ORDER BY clause" (42P20 windowing error).
        WindowFrame::Groups { .. } => {
            if order_len == 0 {
                return Err(exec_err("42P20", "GROUPS mode requires an ORDER BY clause"));
            }
            Ok(())
        }
    }
}

/// v0.10: true for `N PRECEDING` / `N FOLLOWING` bounds.
pub(crate) fn has_offset_bound(b: &FrameBound) -> bool {
    matches!(b, FrameBound::Preceding(_) | FrameBound::Following(_))
}

/// v2.39: PG19's display name for a window function (error messages).
pub(crate) fn window_func_name(func: &WindowFunc) -> String {
    match func {
        WindowFunc::RowNumber => "row_number".to_string(),
        WindowFunc::Rank => "rank".to_string(),
        WindowFunc::DenseRank => "dense_rank".to_string(),
        WindowFunc::PercentRank => "percent_rank".to_string(),
        WindowFunc::CumeDist => "cume_dist".to_string(),
        WindowFunc::Ntile => "ntile".to_string(),
        WindowFunc::Lag => "lag".to_string(),
        WindowFunc::Lead => "lead".to_string(),
        WindowFunc::FirstValue => "first_value".to_string(),
        WindowFunc::LastValue => "last_value".to_string(),
        WindowFunc::NthValue => "nth_value".to_string(),
        WindowFunc::Agg(f) => f.name().to_string(),
        WindowFunc::User(n) => n.clone(),
    }
}

/// v2.39: the (bound, is_start) offset expressions of a frame.
pub(crate) fn frame_bounds(frame: &WindowFrame) -> Vec<(&Expr, bool)> {
    let mut out = Vec::new();
    let (start, end) = match frame {
        WindowFrame::Default => return out,
        WindowFrame::Rows { start, end }
        | WindowFrame::Range { start, end }
        | WindowFrame::Groups { start, end } => (start, end),
    };
    if let FrameBound::Preceding(e) | FrameBound::Following(e) = start {
        out.push((&**e, true));
    }
    if let FrameBound::Preceding(e) | FrameBound::Following(e) = end {
        out.push((&**e, false));
    }
    out
}

/// v2.39: PG19's construct name for a frame mode ("ROWS" / "RANGE" /
/// "GROUPS"), used by the frame-offset error messages.
pub(crate) fn frame_mode_name(frame: &WindowFrame) -> &'static str {
    match frame {
        WindowFrame::Range { .. } => "RANGE",
        WindowFrame::Groups { .. } => "GROUPS",
        _ => "ROWS",
    }
}

/// v2.39: does `e` reference a column of the current query level?
/// Subqueries are their own level and are not descended into (their
/// columns are legal inside a frame offset, PG19 checkExprIsVarFree
/// counts only vars of level 0).
pub(crate) fn expr_has_level_var(e: &Expr) -> bool {
    match e {
        Expr::Column { .. } | Expr::ResolvedCol { .. } | Expr::WholeRow { .. } => true,
        Expr::ScalarSub(_)
        | Expr::ArraySubquery(_)
        | Expr::Exists { .. }
        | Expr::JsonArraySubq { .. } => false,
        Expr::InSub { expr, .. } => expr_has_level_var(expr),
        Expr::Quantified { left, .. } => expr_has_level_var(left),
        _ => {
            let mut found = false;
            expr_walk(e, &mut |x| {
                if matches!(
                    x,
                    Expr::Column { .. } | Expr::ResolvedCol { .. } | Expr::WholeRow { .. }
                ) {
                    found = true;
                }
            });
            found
        }
    }
}

/// v0.10: collect the deduplicated window specifications used at this
/// query level (SELECT list and ORDER BY).
pub(crate) fn collect_windows(stmt: &SelectStmt) -> Vec<ExecWindow> {
    let mut out: Vec<ExecWindow> = Vec::new();
    let mut visit = |e: &Expr| {
        if let Expr::Window {
            func,
            args,
            distinct,
            partition_by,
            order_by,
            frame,
            filter,
            exclusion,
            null_treatment,
            wid: _,
            ..
        } = e
        {
            let w = ExecWindow {
                func: func.clone(),
                args: args.clone(),
                distinct: *distinct,
                partition_by: partition_by.clone(),
                order_by: order_by.clone(),
                frame: frame.clone(),
                // v1.29: FILTER participates in window identity.
                filter: filter.as_deref().cloned(),
                // v1.31: exclusion participates in window identity.
                exclusion: exclusion.clone(),
                // v2.39: null treatment participates in window identity.
                null_treatment: *null_treatment,
            };
            if !out.contains(&w) {
                out.push(w);
            }
        }
    };
    // Walk select items and ORDER BY terms (windows are validated to
    // live only there).
    fn walk(e: &Expr, visit: &mut impl FnMut(&Expr)) {
        match e {
            Expr::Window { .. } => visit(e),
            Expr::Arith { left, right, .. }
            | Expr::And(left, right)
            | Expr::Or(left, right)
            | Expr::Concat(left, right) => {
                walk(left, visit);
                walk(right, visit);
            }
            Expr::Cmp { left, right, .. } => {
                walk(left, visit);
                walk(right, visit);
            }
            Expr::Like { expr, pattern, .. } => {
                walk(expr, visit);
                walk(pattern, visit);
            }
            // v0.68: regex match, like LIKE.
            Expr::Regex { expr, pattern, .. } => {
                walk(expr, visit);
                walk(pattern, visit);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                walk(expr, visit);
                walk(low, visit);
                walk(high, visit);
            }
            Expr::Not(x)
            | Expr::BitNot(x)
            | Expr::Neg(x)
            | Expr::IsNull { expr: x, .. }
            | Expr::IsBool { expr: x, .. } => walk(x, visit),
            Expr::IsDistinctFrom { left, right, .. } => {
                walk(left, visit);
                walk(right, visit);
            }
            Expr::Cast { expr, .. } => walk(expr, visit),
            Expr::Func { args, .. } => {
                for a in args {
                    walk(a, visit);
                }
            }
            Expr::Agg { arg, arg2, .. } => {
                if let Some(a) = arg {
                    walk(a, visit);
                }
                if let Some(a) = arg2 {
                    walk(a, visit);
                }
            }
            Expr::Extract { from, .. } => walk(from, visit),
            Expr::InSub { expr, .. } => walk(expr, visit),
            // v2.51: CASE arms (operand, WHEN conditions, results,
            // ELSE) can all carry window calls — PG19 allows
            // `CASE WHEN avg(x) OVER (...) < y THEN ... END`; the
            // walk previously stopped at CASE, so such windows were
            // never collected and failed "window without context".
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                if let Some(o) = operand {
                    walk(o, visit);
                }
                for (w, r) in whens {
                    walk(w, visit);
                    walk(r, visit);
                }
                if let Some(e) = else_ {
                    walk(e, visit);
                }
            }
            Expr::CastNamed { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::NamedArg { expr, .. }
            | Expr::FieldAccess { expr, .. } => walk(expr, visit),
            Expr::AtTimeZone { expr, zone } => {
                walk(expr, visit);
                if let Some(z) = zone {
                    walk(z, visit);
                }
            }
            Expr::Subscript { array, indices } => {
                walk(array, visit);
                for i in indices {
                    walk(i, visit);
                }
            }
            Expr::Slice { array, bounds } => {
                walk(array, visit);
                for (l, u) in bounds {
                    if let Some(x) = l {
                        walk(x, visit);
                    }
                    if let Some(x) = u {
                        walk(x, visit);
                    }
                }
            }
            Expr::Row(elems) | Expr::ArrayCtor { elems, .. } => {
                for e in elems {
                    walk(e, visit);
                }
            }
            Expr::JsonOp { left, right, .. } | Expr::UserOp { left, right, .. } => {
                walk(left, visit);
                walk(right, visit);
            }
            _ => {}
        }
    }
    for item in &stmt.items {
        if let SelectItem::Expr { expr, .. } = item {
            walk(expr, &mut visit);
        }
    }
    for o in &stmt.order_by {
        walk(&o.expr, &mut visit);
    }
    // v0.52: window functions are legal inside DISTINCT ON expressions.
    for e in &stmt.distinct_on {
        walk(e, &mut visit);
    }
    out
}

/// v0.10: stamp each `Expr::Window` with its deduplicated index.
pub(crate) fn assign_window_ids(stmt: &mut SelectStmt, windows: &[ExecWindow]) {
    fn stamp(e: &mut Expr, windows: &[ExecWindow]) {
        match e {
            Expr::Window {
                func,
                args,
                distinct,
                partition_by,
                order_by,
                frame,
                wid,
                filter,
                exclusion,
                null_treatment,
                ..
            } => {
                let w = ExecWindow {
                    func: func.clone(),
                    args: args.clone(),
                    distinct: *distinct,
                    partition_by: partition_by.clone(),
                    order_by: order_by.clone(),
                    frame: frame.clone(),
                    // v1.29: FILTER participates in window identity.
                    filter: filter.as_deref().cloned(),
                    // v1.31: exclusion participates in window identity.
                    exclusion: exclusion.clone(),
                    // v2.39: null treatment participates in window identity.
                    null_treatment: *null_treatment,
                };
                *wid = windows.iter().position(|x| x == &w).unwrap_or(0);
            }
            Expr::Arith { left, right, .. }
            | Expr::And(left, right)
            | Expr::Or(left, right)
            | Expr::Concat(left, right) => {
                stamp(left, windows);
                stamp(right, windows);
            }
            Expr::Cmp { left, right, .. } => {
                stamp(left, windows);
                stamp(right, windows);
            }
            Expr::Like { expr, pattern, .. } => {
                stamp(expr, windows);
                stamp(pattern, windows);
            }
            // v0.68: regex match, like LIKE.
            Expr::Regex { expr, pattern, .. } => {
                stamp(expr, windows);
                stamp(pattern, windows);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                stamp(expr, windows);
                stamp(low, windows);
                stamp(high, windows);
            }
            Expr::Not(x)
            | Expr::BitNot(x)
            | Expr::Neg(x)
            | Expr::IsNull { expr: x, .. }
            | Expr::IsBool { expr: x, .. } => stamp(x, windows),
            Expr::IsDistinctFrom { left, right, .. } => {
                stamp(left, windows);
                stamp(right, windows);
            }
            Expr::Cast { expr, .. } => stamp(expr, windows),
            Expr::Func { args, .. } => {
                for a in args {
                    stamp(a, windows);
                }
            }
            Expr::Agg { arg, arg2, .. } => {
                if let Some(a) = arg {
                    stamp(a, windows);
                }
                if let Some(a) = arg2 {
                    stamp(a, windows);
                }
            }
            Expr::Extract { from, .. } => stamp(from, windows),
            Expr::InSub { expr, .. } => stamp(expr, windows),
            // v2.51: mirror collect_windows' walk (CASE and the
            // transparent/container wrappers) so every collected
            // window also gets its id stamped.
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                if let Some(o) = operand {
                    stamp(o, windows);
                }
                for (w, r) in whens {
                    stamp(w, windows);
                    stamp(r, windows);
                }
                if let Some(e) = else_ {
                    stamp(e, windows);
                }
            }
            Expr::CastNamed { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::NamedArg { expr, .. }
            | Expr::FieldAccess { expr, .. } => stamp(expr, windows),
            Expr::AtTimeZone { expr, zone } => {
                stamp(expr, windows);
                if let Some(z) = zone {
                    stamp(z, windows);
                }
            }
            Expr::Subscript { array, indices } => {
                stamp(array, windows);
                for i in indices {
                    stamp(i, windows);
                }
            }
            Expr::Slice { array, bounds } => {
                stamp(array, windows);
                for (l, u) in bounds {
                    if let Some(x) = l {
                        stamp(x, windows);
                    }
                    if let Some(x) = u {
                        stamp(x, windows);
                    }
                }
            }
            Expr::Row(elems) | Expr::ArrayCtor { elems, .. } => {
                for e in elems {
                    stamp(e, windows);
                }
            }
            Expr::JsonOp { left, right, .. } | Expr::UserOp { left, right, .. } => {
                stamp(left, windows);
                stamp(right, windows);
            }
            _ => {}
        }
    }
    for item in &mut stmt.items {
        if let SelectItem::Expr { expr, .. } = item {
            stamp(expr, windows);
        }
    }
    for o in &mut stmt.order_by {
        stamp(&mut o.expr, windows);
    }
    // v0.52: stamp DISTINCT ON window expressions too.
    for e in &mut stmt.distinct_on {
        stamp(e, windows);
    }
}

/// v0.10: precomputed input values for one window: partition keys,
/// order keys, and argument values, one entry per input row.
pub(crate) struct WindowInput {
    pub(crate) part_keys: Vec<Vec<Value>>,
    pub(crate) order_keys: Vec<Vec<Value>>,
    pub(crate) arg_vals: Vec<Vec<Value>>,
    /// v1.29: per-row FILTER results for windowed aggregates (PG19
    /// nodeWindowAgg.c "Skip anything FILTERed out"); `true` for every
    /// row when the spec has no FILTER.
    pub(crate) filter_vals: Vec<bool>,
    /// v2.39: the frame's start/end offset values, evaluated once per
    /// spec (PG19 nodeWindowAgg.c `EvalWindowFrameOffset` runs once,
    /// before the first row) with the first input row's scope.
    /// `None` when the bound carries no offset. For ROWS/GROUPS the
    /// value is the coerced count (`Value::BigInt`, non-negative);
    /// for RANGE it is the raw offset value (numeric or interval).
    pub(crate) off_start: Option<Value>,
    pub(crate) off_end: Option<Value>,
    /// v2.51: PG19 nodeWindowAgg.c disables the not-null info cache
    /// for window arguments containing volatile functions or
    /// subplans (`notnull_info_cacheable`): first_value / last_value
    /// / nth_value / lead / lag then RE-EVALUATE the argument on
    /// every seek, in partition order, instead of reading a value
    /// precomputed in input order. When this is set, `arg_vals[*][0]`
    /// holds NULL placeholders and `compute_partition` evaluates
    /// argument 0 on demand through the LazyWindowCtx.
    pub(crate) lazy_arg0: bool,
}

/// v2.51: the evaluation context for lazy window arguments (see
/// WindowInput::lazy_arg0): the plain (non-aggregated) query's
/// outer scopes, FROM schema and input rows, against which a
/// volatile argument expression is re-evaluated per seek.
pub(crate) struct LazyWindowCtx<'a> {
    pub(crate) outer: &'a [Scope<'a>],
    pub(crate) schema: &'a [QCol],
    pub(crate) rows: &'a [QRow],
}

/// v2.51: does this spec's first argument need PG19's lazy
/// (re-evaluated per seek) treatment? Only the navigation
/// functions consult their argument through the frame/partition
/// seeks that re-evaluate; aggregates and the ranking functions
/// read each row's argument exactly once, in input order, which
/// the eager gather already matches.
pub(crate) fn spec_lazy_arg0(db: &crate::storage::Database, spec: &ExecWindow) -> bool {
    matches!(
        spec.func,
        WindowFunc::FirstValue
            | WindowFunc::LastValue
            | WindowFunc::NthValue
            | WindowFunc::Lag
            | WindowFunc::Lead
    ) && spec.args.first().is_some_and(|a| expr_is_volatile(db, a))
}

/// v2.39: coerce a ROWS/GROUPS frame offset value to a row count
/// (PG19 parse_clause.c coerces the offset expression to int8;
/// nodeWindowAgg.c rejects NULL with 22004 and negative counts with
/// 22013 ERRCODE_INVALID_PRECEDING_OR_FOLLOWING_SIZE).
pub(crate) fn frame_offset_count(v: &Value, is_start: bool) -> Result<i64, ExecError> {
    let c: i64 = match v {
        Value::SmallInt(i) => *i as i64,
        Value::Int(i) => *i,
        Value::BigInt(i) => *i,
        Value::Float(f) => f.round() as i64,
        Value::Float4(f) => (*f as f64).round() as i64,
        Value::Numeric(n) => n.to_f64().round() as i64,
        Value::Text(s) => s
            .trim()
            .parse::<i64>()
            .or_else(|_| s.trim().parse::<f64>().map(|f| f.round() as i64))
            .map_err(|_| {
                exec_err(
                    "42804",
                    "argument of ROWS must be integer, not a non-numeric value".to_string(),
                )
            })?,
        _ => {
            return Err(exec_err(
                "42804",
                format!(
                    "argument of ROWS must be integer, not type {}",
                    v.type_name().to_lowercase()
                ),
            ));
        }
    };
    if c < 0 {
        return Err(exec_err(
            "22013",
            if is_start {
                "frame starting offset must not be negative"
            } else {
                "frame ending offset must not be negative"
            },
        ));
    }
    Ok(c)
}

/// v2.39: evaluate a window spec's frame offset expressions once
/// (PG19 `EvalWindowFrameOffset`), with the given (first-row) scope.
/// Returns (start offset, end offset) as stored on `WindowInput`.
pub(crate) fn eval_frame_offsets(
    q: &mut Q,
    scopes: &[Scope],
    spec: &ExecWindow,
) -> Result<(Option<Value>, Option<Value>), ExecError> {
    let rows_mode = matches!(
        spec.frame,
        WindowFrame::Rows { .. } | WindowFrame::Groups { .. }
    );
    // v2.39 finisher: static type of a single ORDER BY key, for the
    // analysis-time RANGE operator check below (PG19 resolves the
    // bound through the key's own +/- operator at parse analysis,
    // so the error fires even on an empty input — the per-row path
    // in range_frame never runs there).
    let key_ty: Option<ColType> = if spec.order_by.len() == 1 {
        match &spec.order_by[0].expr {
            Expr::ResolvedCol { frame, idx } => scopes
                .get(*frame)
                .and_then(|s| s.schema.get(*idx))
                .map(|c| c.ty.clone()),
            Expr::Column { name, .. } => scopes.iter().rev().find_map(|s| {
                s.schema
                    .iter()
                    .find(|c| &c.name == name)
                    .map(|c| c.ty.clone())
            }),
            _ => None,
        }
    } else {
        None
    };
    let mut eval_one = |b: &FrameBound, is_start: bool| -> Result<Option<Value>, ExecError> {
        let e = match b {
            FrameBound::Preceding(e) | FrameBound::Following(e) => e,
            _ => return Ok(None),
        };
        // v2.39 finisher: PG19 42883 — a float8/float4-cast RANGE
        // offset on a numeric ORDER BY key has no numeric -/+ float8
        // operator. (A bare decimal literal is NOT this: PG coerces
        // the unknown-typed literal to numeric, and this engine's
        // Literal::Decimal follows that path.)
        if !rows_mode && matches!(key_ty, Some(ColType::Numeric(_))) {
            if let Expr::Cast {
                to: ColType::Float | ColType::Float4,
                ..
            } = &**e
            {
                let op = if matches!(b, FrameBound::Preceding(_)) {
                    "-"
                } else {
                    "+"
                };
                return Err(exec_err(
                    "42883",
                    format!("operator does not exist: numeric {op} double precision"),
                ));
            }
        }
        let v = eval_expr(q, scopes, e)?;
        if matches!(v, Value::Null) {
            return Err(exec_err(
                "22004",
                if is_start {
                    "frame starting offset must not be null"
                } else {
                    "frame ending offset must not be null"
                },
            ));
        }
        if rows_mode {
            Ok(Some(Value::BigInt(frame_offset_count(&v, is_start)?)))
        } else {
            // v2.39 finisher: PG19 nodeWindowAgg RANGE-offset
            // validation, applied once per partition with the offset
            // value: a negative offset is 42P20 "invalid preceding
            // or following size in window function" (interval
            // offsets included — '-70 min', '-1 year',
            // '-infinity'), and a NaN offset is "argument of RANGE
            // must not be NaN". The inherited code skipped both
            // checks, so PG-error statements silently succeeded.
            let neg_err = || {
                exec_err(
                    "42P20",
                    "invalid preceding or following size in window function",
                )
            };
            let nan_err = || exec_err("22023", "argument of RANGE must not be NaN");
            let check_num = |f: f64| -> Result<(), ExecError> {
                if f.is_nan() {
                    Err(nan_err())
                } else if f < 0.0 {
                    Err(neg_err())
                } else {
                    Ok(())
                }
            };
            match &v {
                Value::Interval(iv) => {
                    if crate::datetime::interval_cmp(iv, &crate::datetime::Interval::zero())
                        == std::cmp::Ordering::Less
                    {
                        return Err(neg_err());
                    }
                }
                Value::Float(f) => check_num(*f)?,
                Value::Float4(f) => check_num(*f as f64)?,
                Value::Numeric(n) => check_num(n.to_f64())?,
                Value::SmallInt(i) => {
                    if *i < 0 {
                        return Err(neg_err());
                    }
                }
                Value::Int(i) => {
                    if *i < 0 {
                        return Err(neg_err());
                    }
                }
                Value::BigInt(i) => {
                    if *i < 0 {
                        return Err(neg_err());
                    }
                }
                Value::Text(s) => {
                    if let Ok(f) = s.trim().parse::<f64>() {
                        check_num(f)?;
                    } else if let Ok(iv) = crate::datetime::parse_interval(s) {
                        if crate::datetime::interval_cmp(&iv, &crate::datetime::Interval::zero())
                            == std::cmp::Ordering::Less
                        {
                            return Err(neg_err());
                        }
                    }
                }
                _ => {}
            }
            Ok(Some(v))
        }
    };
    let (start, end) = match &spec.frame {
        WindowFrame::Default => (None, None),
        WindowFrame::Rows { start, end }
        | WindowFrame::Range { start, end }
        | WindowFrame::Groups { start, end } => (eval_one(start, true)?, eval_one(end, false)?),
    };
    Ok((start, end))
}

/// v0.10: compare two order-key vectors using the window's ORDER BY
/// terms (direction + null placement).
pub(crate) fn compare_window_keys(
    a: &[Value],
    b: &[Value],
    order_by: &[OrderTerm],
) -> Result<Ordering, ExecError> {
    for (i, o) in order_by.iter().enumerate() {
        let av = a.get(i).unwrap_or(&Value::Null);
        let bv = b.get(i).unwrap_or(&Value::Null);
        let ord = compare_values(av, bv, o.desc, o.nulls_first)?;
        if ord != Ordering::Equal {
            return Ok(ord);
        }
    }
    Ok(Ordering::Equal)
}

/// v0.10: peer test for ranking and RANGE frames: all order keys equal
/// (NULL = NULL for peer grouping, like Postgres).
pub(crate) fn window_keys_equal(a: &[Value], b: &[Value]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for (x, y) in a.iter().zip(b.iter()) {
        let eq = match (x, y) {
            (Value::Null, Value::Null) => true,
            (Value::Null, _) | (_, Value::Null) => false,
            _ => {
                let mut ka = Vec::new();
                let mut kb = Vec::new();
                value_key(x, &mut ka);
                value_key(y, &mut kb);
                ka == kb
            }
        };
        if !eq {
            return false;
        }
    }
    true
}

/// v2.51: resolve a ROWS frame to an inclusive (start, end) position
/// span, PG19 nodeWindowAgg.c style: the raw bound positions are
/// computed WITHOUT clamping (a start `k PRECEDING` at row 0 is
/// position -k; an end `k FOLLOWING` can pass the partition end),
/// then clamped to the partition — the frame is empty exactly when
/// the clamped start passes the clamped end. The v0.10 `rows_bound`
/// clamped each bound independently into [0, n-1], which turned a
/// genuinely empty frame (e.g. `ROWS BETWEEN 2 PRECEDING AND
/// 1 PRECEDING` on the first row, or a start of
/// `9223372036854775807 FOLLOWING`) into a one-row frame.
pub(crate) fn rows_frame_span(
    start: &FrameBound,
    end: &FrameBound,
    pos: usize,
    n: usize,
    off_start: i64,
    off_end: i64,
) -> (usize, usize) {
    let pos = pos as i128;
    let n128 = n as i128;
    let s_raw: i128 = match start {
        FrameBound::UnboundedPreceding => 0,
        FrameBound::Preceding(_) => pos - off_start as i128,
        FrameBound::CurrentRow => pos,
        FrameBound::Following(_) => pos + off_start as i128,
        // PG: frame head goes to one past the last row.
        FrameBound::UnboundedFollowing => n128,
    };
    let e_raw: i128 = match end {
        // PG: frame tail (one past the last frame row) goes to 0.
        FrameBound::UnboundedPreceding => -1,
        FrameBound::Preceding(_) => pos - off_end as i128,
        FrameBound::CurrentRow => pos,
        FrameBound::Following(_) => pos + off_end as i128,
        FrameBound::UnboundedFollowing => n128 - 1,
    };
    let s = s_raw.clamp(0, n128);
    let e = e_raw.clamp(-1, n128 - 1);
    if s > e {
        (1, 0)
    } else {
        (s as usize, e as usize)
    }
}

/// v2.39: the evaluated offset count stored for a bound (ROWS/GROUPS
/// offsets are coerced to `Value::BigInt` at gather time).
pub(crate) fn stored_count(v: &Option<Value>) -> i64 {
    match v {
        Some(Value::BigInt(i)) => *i,
        _ => 0,
    }
}

/// v1.31: resolve a GROUPS frame to an inclusive (start, end) position
/// range (PG19 nodeWindowAgg.c `update_frameheadpos` /
/// `update_frametailpos` GROUPS branches). `peer_id` numbers the
/// partition's peer groups 0, 1, 2, … from the partition start
/// (contiguous runs — the partition is ordered by the window ORDER
/// BY); bounds count groups, not rows. Empty frame is `(1, 0)`, like
/// the other modes.
///
/// Bound mapping (PG, verbatim semantics):
/// - start: UNBOUNDED PRECEDING → 0; CURRENT ROW → first row of the
///   current group; `k` PRECEDING → first row of group `curg − k`
///   (clamped at 0); `k` FOLLOWING → first row of group `curg + k`
///   (past the last group → empty frame).
/// - end: UNBOUNDED FOLLOWING → `n − 1`; CURRENT ROW → last row of the
///   current group; `k` PRECEDING → last row of group `curg − k`
///   (before group 0 → empty frame); `k` FOLLOWING → last row of group
///   `curg + k` (past the last group → `n − 1`).
pub(crate) fn groups_frame(
    peer_id: &[usize],
    pos: usize,
    start: &FrameBound,
    end: &FrameBound,
    off_start: i64,
    off_end: i64,
) -> (usize, usize) {
    let n = peer_id.len();
    debug_assert!(n > 0 && pos < n);
    let maxg = peer_id.iter().copied().max().unwrap_or(0);
    let curg = peer_id[pos];
    // First/last position of each group (groups are contiguous runs).
    let mut first = vec![usize::MAX; maxg + 1];
    let mut last = vec![0usize; maxg + 1];
    for (p, &g) in peer_id.iter().enumerate() {
        if first[g] == usize::MAX {
            first[g] = p;
        }
        last[g] = p;
    }
    let s = match start {
        FrameBound::UnboundedPreceding => 0,
        FrameBound::CurrentRow => first[curg],
        FrameBound::Preceding(_) => {
            let target = curg as i128 - off_start as i128;
            first[target.max(0) as usize]
        }
        FrameBound::Following(_) => {
            let target = curg as i128 + off_start as i128;
            if target > maxg as i128 {
                return (1, 0);
            }
            first[target as usize]
        }
        FrameBound::UnboundedFollowing => return (1, 0),
    };
    let e = match end {
        FrameBound::UnboundedFollowing => n - 1,
        FrameBound::CurrentRow => last[curg],
        FrameBound::Preceding(_) => {
            let target = curg as i128 - off_end as i128;
            if target < 0 {
                return (1, 0);
            }
            last[target as usize]
        }
        FrameBound::Following(_) => {
            let target = curg as i128 + off_end as i128;
            last[target.min(maxg as i128) as usize]
        }
        FrameBound::UnboundedPreceding => return (1, 0),
    };
    if s > e {
        return (1, 0);
    }
    (s, e)
}

/// v1.31: PG19 `row_is_in_frame` exclusion half — true when the frame
/// row at partition position `p` is excluded from the current row `j`'s
/// frame by the window's `EXCLUDE` clause:
/// - `EXCLUDE CURRENT ROW`: `p == j`.
/// - `EXCLUDE GROUP`: every row of `j`'s peer group (with no ORDER BY
///   all rows are peers — `peer_id` is all zeros — so everything is
///   excluded).
/// - `EXCLUDE TIES`: `j`'s peers except `j` itself (with no ORDER BY,
///   everything but `j`).
/// Aggregates skip excluded rows' transitions; first/last/nth_value
/// navigate to the first/last/nth non-excluded row (PG19
/// `WindowGetFuncArgInFrame` HEAD/TAIL adjustments). lead/lag are
/// physical navigation (`WINDOW_SEEK_CURRENT`) — no exclusion, untouched.
pub(crate) fn frame_excluded(
    exclusion: &FrameExclusion,
    peer_id: &[usize],
    j: usize,
    p: usize,
) -> bool {
    match exclusion {
        FrameExclusion::NoOthers => false,
        FrameExclusion::CurrentRow => p == j,
        FrameExclusion::Group => peer_id[p] == peer_id[j],
        FrameExclusion::Ties => p != j && peer_id[p] == peer_id[j],
    }
}

/// v0.10: resolve a window frame to an inclusive (start, end) position
/// range within the ordered partition.
/// v1.31: `peer_id` is the partition's peer-group numbering (PG19
/// nodeWindowAgg.c `currentgroup`), needed for GROUPS mode and for
/// frame exclusion.
pub(crate) fn resolve_frame(
    spec: &ExecWindow,
    input: &WindowInput,
    idxs: &[usize],
    pos: usize,
    peer_id: &[usize],
    cursor: &mut RangeFrameCursor,
) -> Result<(usize, usize), ExecError> {
    let n = idxs.len();
    if n == 0 {
        return Ok((0, 0));
    }
    let order_len = spec.order_by.len();
    // v1.31: GROUPS mode — bounds count peer groups, not rows (PG19
    // nodeWindowAgg.c `update_frameheadpos` / `update_frametailpos`
    // GROUPS branches). Frame bounds ignore exclusion (PG comment,
    // verbatim: "computed without regard for any window exclusion
    // clause"); exclusion is applied per-row by the callers.
    if let WindowFrame::Groups { start, end } = &spec.frame {
        return Ok(groups_frame(
            peer_id,
            pos,
            start,
            end,
            stored_count(&input.off_start),
            stored_count(&input.off_end),
        ));
    }
    // Effective frame (Postgres default rule).
    let (is_range, start, end): (bool, FrameBound, FrameBound) = match &spec.frame {
        WindowFrame::Default => {
            if order_len > 0 {
                (true, FrameBound::UnboundedPreceding, FrameBound::CurrentRow)
            } else {
                (
                    false,
                    FrameBound::UnboundedPreceding,
                    FrameBound::UnboundedFollowing,
                )
            }
        }
        WindowFrame::Rows { start, end } => (false, start.clone(), end.clone()),
        WindowFrame::Range { start, end } => (true, start.clone(), end.clone()),
        // v1.31: GROUPS returns early above; this arm is unreachable but
        // required for exhaustiveness.
        WindowFrame::Groups { .. } => unreachable!("GROUPS handled before frame dispatch"),
    };
    if !is_range {
        // v2.51: raw-position span (empty frames stay empty).
        return Ok(rows_frame_span(
            &start,
            &end,
            pos,
            n,
            stored_count(&input.off_start),
            stored_count(&input.off_end),
        ));
    }
    // RANGE mode without ORDER BY: no ordering values exist, so every
    // row is a peer of every other; resolve positionally like ROWS.
    let key_at = |p: usize| -> &[Value] { &input.order_keys[idxs[p]] };
    if order_len == 0 {
        return Ok(rows_frame_span(
            &start,
            &end,
            pos,
            n,
            stored_count(&input.off_start),
            stored_count(&input.off_end),
        ));
    }
    // RANGE mode: the frame is all rows whose single order key lies in
    // the [lo, hi] value interval derived from the bounds (Postgres
    // value-based RANGE semantics; CURRENT ROW expands to peers via the
    // interval). NULL order keys never match.
    if order_len > 1
        && matches!(
            (&start, &end),
            (FrameBound::Preceding(_), _)
                | (FrameBound::Following(_), _)
                | (_, FrameBound::Preceding(_))
                | (_, FrameBound::Following(_))
        )
    {
        return Err(exec_err(
            "0A000",
            "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY expression",
        ));
    }
    let cur = key_at(pos).first().unwrap_or(&Value::Null).clone();
    // v0.10: RANGE without offsets uses peer semantics (works for any
    // orderable type, like Postgres); offsets require numeric.
    let has_offset = has_offset_bound(&start) || has_offset_bound(&end);
    if !has_offset {
        // Peer-based: expand CURRENT ROW to the peer group.
        // Use the ORDER BY direction for the comparison.
        let (desc, nulls_first) = spec
            .order_by
            .first()
            .map(|o| (o.desc, o.nulls_first))
            .unwrap_or((false, None));
        let is_peer = |a: &Value, b: &Value| -> bool {
            // NULLs are peers of each other (they sort together).
            match (a, b) {
                (Value::Null, Value::Null) => true,
                (Value::Null, _) | (_, Value::Null) => false,
                _ => matches!(
                    compare_values(a, b, desc, nulls_first),
                    Ok(std::cmp::Ordering::Equal)
                ),
            }
        };
        let bound_pos = |b: &FrameBound, is_start: bool| -> usize {
            match b {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::UnboundedFollowing => n - 1,
                FrameBound::CurrentRow => {
                    if is_start {
                        // First peer at or before pos.
                        let mut s = pos;
                        while s > 0 && is_peer(key_at(s - 1).first().unwrap_or(&Value::Null), &cur)
                        {
                            s -= 1;
                        }
                        s
                    } else {
                        // Last peer at or after pos.
                        let mut e = pos;
                        while e + 1 < n
                            && is_peer(key_at(e + 1).first().unwrap_or(&Value::Null), &cur)
                        {
                            e += 1;
                        }
                        e
                    }
                }
                // Unreachable: has_offset is false.
                FrameBound::Preceding(_) | FrameBound::Following(_) => pos,
            }
        };
        let s = bound_pos(&start, true);
        let e = bound_pos(&end, false);
        // An inverted span (e.g. start after end) is empty.
        if s > e {
            return Ok((1, 0));
        }
        return Ok((s, e));
    }
    // RANGE with offsets. v2.51: PG19 nodeWindowAgg.c semantics,
    // transcribed from update_frameheadpos / update_frametailpos —
    // the frame head is the first row (scanning in partition order)
    // satisfying the start bound's in_range test, the frame tail is
    // the last row satisfying the end bound's, with the (sub, less)
    // flag pair flipped for DESC, and the scans' NULL-key stop rules
    // reproduced exactly (a NULL current key's frame is its NULL peer
    // group; NULL keys are otherwise reachable only when a scan's
    // boundary lands in the NULL region, exactly as in PG). The
    // v2.39 code computed f64 bound values (cur ± offset) and compared
    // with IEEE >= / <=: that inverted DESC frames, lost int8/numeric
    // precision, mishandled NaN keys (PG orders NaN above all values
    // and equal to itself) and raised spurious 22008/0A000 for
    // 'infinity' offsets and timetz/interval order keys.
    let off_start = input.off_start.clone();
    let off_end = input.off_end.clone();
    // v2.39 finisher (kept): PG19 parse analysis resolves the RANGE
    // bound through the order key's own +/- operator; a float8 offset
    // on a numeric key has none (42883 "operator does not exist:
    // numeric - double precision"). A bare decimal-literal offset
    // coerces to numeric in PG — its evaluated Value::Float is not
    // the 42883 case (the cast-typed form is also rejected earlier,
    // in eval_frame_offsets).
    for (b, off) in [(&start, &off_start), (&end, &off_end)] {
        let decimal_literal = matches!(
            b,
            FrameBound::Preceding(e) | FrameBound::Following(e)
                if matches!(e.as_ref(), Expr::Literal(Literal::Decimal(_)))
        );
        if !decimal_literal && matches!(cur, Value::Numeric(_)) {
            if let Some(Value::Float(_)) | Some(Value::Float4(_)) = off {
                let op = if matches!(b, FrameBound::Preceding(_)) {
                    "-"
                } else {
                    "+"
                };
                return Err(exec_err(
                    "42883",
                    format!("operator does not exist: numeric {op} double precision"),
                ));
            }
        }
    }
    range_offset_frame(spec, input, idxs, pos, peer_id, &start, &end, &cur, cursor)
}

/// Bolt: incremental state for `range_offset_frame`'s head/tail scans
/// across one partition. PG19's own `update_frameheadpos` /
/// `update_frametailpos` never rescan from the partition start: for a
/// fixed (non-volatile-per-row) offset, the head and tail indices are
/// monotonically non-decreasing as `pos` advances (the order-key
/// sequence is monotonic in the ORDER BY direction, so the `cur ±
/// offset` threshold moves the same way regardless of ASC/DESC, and
/// NULLs sit in one contiguous run at a fixed end of that sequence).
/// Each `resolve_frame` call for the same spec+partition therefore
/// resumes the scan from the previous call's result instead of
/// restarting at 0, turning the former O(n) rescan per row (O(n^2)
/// per partition) into an amortized O(1) per row.
#[derive(Default)]
pub(crate) struct RangeFrameCursor {
    head: usize,
    tail: i64,
}

impl RangeFrameCursor {
    pub(crate) fn new() -> Self {
        Self { head: 0, tail: -1 }
    }
}

/// v2.51: resolve a RANGE frame with at least one offset bound by
/// simulating PG19's frame head/tail scans (see `resolve_frame`).
/// CURRENT ROW bounds resolve to the current row's peer group;
/// UNBOUNDED bounds to the partition edges.
pub(crate) fn range_offset_frame(
    spec: &ExecWindow,
    input: &WindowInput,
    idxs: &[usize],
    pos: usize,
    peer_id: &[usize],
    start: &FrameBound,
    end: &FrameBound,
    cur: &Value,
    cursor: &mut RangeFrameCursor,
) -> Result<(usize, usize), ExecError> {
    let n = idxs.len();
    let term = &spec.order_by[0];
    let desc = term.desc;
    let nulls_first = term.nulls_first.unwrap_or(desc);
    let key = |p: usize| -> &Value { input.order_keys[idxs[p]].first().unwrap_or(&Value::Null) };
    // For a numeric current key, a bare decimal-literal offset
    // (evaluated as Value::Float) is PG's coerced numeric value —
    // recover the exact decimal from the literal text.
    let eff_off = |b: &FrameBound, off: &Option<Value>| -> Option<Value> {
        if matches!(cur, Value::Numeric(_)) {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = b {
                if let Expr::Literal(Literal::Decimal(s)) = e.as_ref() {
                    if let Some(Value::Float(_)) = off {
                        if let Ok(nv) = Numeric::parse(s) {
                            return Some(Value::Numeric(nv));
                        }
                    }
                }
            }
        }
        off.clone()
    };
    let s: i64 = match start {
        FrameBound::UnboundedPreceding => 0,
        FrameBound::UnboundedFollowing => n as i64,
        FrameBound::CurrentRow => {
            let g = peer_id[pos];
            let mut s = pos;
            while s > 0 && peer_id[s - 1] == g {
                s -= 1;
            }
            s as i64
        }
        FrameBound::Preceding(_) | FrameBound::Following(_) => {
            // PG: sub = (bound is PRECEDING), less = false; DESC
            // flips both.
            let mut sub = matches!(start, FrameBound::Preceding(_));
            let mut less = false;
            if desc {
                sub = !sub;
                less = true;
            }
            let off = eff_off(start, &input.off_start);
            let mut s = n as i64;
            let mut p = cursor.head.min(n);
            while p < n {
                if range_head_stops(key(p), cur, &off, sub, less, nulls_first)? {
                    s = p as i64;
                    break;
                }
                p += 1;
            }
            cursor.head = s.max(0) as usize;
            s
        }
    };
    let e: i64 = match end {
        FrameBound::UnboundedFollowing => n as i64 - 1,
        FrameBound::UnboundedPreceding => -1,
        FrameBound::CurrentRow => {
            let g = peer_id[pos];
            let mut e = pos;
            while e + 1 < n && peer_id[e + 1] == g {
                e += 1;
            }
            e as i64
        }
        FrameBound::Preceding(_) | FrameBound::Following(_) => {
            // PG: sub = (bound is PRECEDING), less = true; DESC
            // flips both.
            let mut sub = matches!(end, FrameBound::Preceding(_));
            let mut less = true;
            if desc {
                sub = !sub;
                less = false;
            }
            let off = eff_off(end, &input.off_end);
            let mut e = cursor.tail;
            let mut p = (cursor.tail + 1).max(0) as usize;
            while p < n {
                if range_tail_advances(key(p), cur, &off, sub, less, nulls_first)? {
                    e = p as i64;
                    p += 1;
                } else {
                    break;
                }
            }
            cursor.tail = e;
            e
        }
    };
    if s > e {
        Ok((1, 0))
    } else {
        Ok((s as usize, e as usize))
    }
}

/// v2.51: PG19 frame-head scan stop test for one candidate row:
/// true when the head scan stops at this row (it is the frame head).
/// NULL handling is nodeWindowAgg.c's, verbatim: with NULLS FIRST
/// the head advances only over a NULL key when the current key is
/// not NULL; with NULLS LAST it advances only over a non-NULL key
/// when the current key is NULL.
pub(crate) fn range_head_stops(
    k: &Value,
    cur: &Value,
    off: &Option<Value>,
    sub: bool,
    less: bool,
    nulls_first: bool,
) -> Result<bool, ExecError> {
    if matches!(k, Value::Null) || matches!(cur, Value::Null) {
        let advance = if nulls_first {
            matches!(k, Value::Null) && !matches!(cur, Value::Null)
        } else {
            !matches!(k, Value::Null) && matches!(cur, Value::Null)
        };
        return Ok(!advance);
    }
    in_range(k, cur, off, sub, less)
}

/// v2.51: PG19 frame-tail scan advance test for one candidate row:
/// true when this row is inside the frame (the tail scan advances
/// past it). NULL handling is nodeWindowAgg.c's, verbatim: with
/// NULLS FIRST the tail advances only over NULL keys; with NULLS
/// LAST it advances only when the current key is NULL.
pub(crate) fn range_tail_advances(
    k: &Value,
    cur: &Value,
    off: &Option<Value>,
    sub: bool,
    less: bool,
    nulls_first: bool,
) -> Result<bool, ExecError> {
    if matches!(k, Value::Null) || matches!(cur, Value::Null) {
        let advance = if nulls_first {
            matches!(k, Value::Null)
        } else {
            matches!(cur, Value::Null)
        };
        return Ok(advance);
    }
    in_range(k, cur, off, sub, less)
}

/// v2.51: PG19's `in_range` support-function semantics:
/// `in_range(val, base, offset, sub, less)` tests `val <= base ±
/// offset` (less) or `val >= base ± offset` (not less), where the
/// sign is `-` when `sub` and `+` otherwise. Each ORDER BY type
/// family has its own C implementation (float.c, int.c/int8.c,
/// numeric.c, timestamp.c, date.c); this dispatches on the base
/// (current-row key) type and transcribes each one's NaN /
/// infinity / overflow rules. Offset validity (non-negative,
/// non-NaN) was already enforced in `eval_frame_offsets`.
pub(crate) fn in_range(
    val: &Value,
    base: &Value,
    off: &Option<Value>,
    sub: bool,
    less: bool,
) -> Result<bool, ExecError> {
    let off = off.clone().unwrap_or(Value::Null);
    // Temporal families take interval offsets.
    if matches!(
        base,
        Value::Date(_)
            | Value::Timestamp(_)
            | Value::Timestamptz(_)
            | Value::Time(_)
            | Value::TimeTz(..)
            | Value::Interval(_)
    ) {
        return in_range_temporal(val, base, &off, sub, less);
    }
    // Float family: either side float (the other coerces to float8).
    if matches!(val, Value::Float(_) | Value::Float4(_))
        || matches!(base, Value::Float(_) | Value::Float4(_))
    {
        let v = range_as_f64(val)?;
        let b = range_as_f64(base)?;
        let o = range_as_f64(&off)?;
        if o.is_nan() {
            return Err(exec_err(
                "22013",
                "invalid preceding or following size in window function",
            ));
        }
        return Ok(in_range_f64(v, b, o, sub, less));
    }
    // Numeric family (float offsets were rejected in resolve_frame).
    if matches!(val, Value::Numeric(_)) || matches!(base, Value::Numeric(_)) {
        let to_num = |v: &Value| -> Result<Numeric, ExecError> {
            to_numeric_opt(v).ok_or_else(|| {
                exec_err(
                    "0A000",
                    "RANGE offset requires a numeric ORDER BY expression",
                )
            })
        };
        let v = to_num(val)?;
        let b = to_num(base)?;
        let o = to_num(&off)?;
        return in_range_numeric(&v, &b, &o, sub, less);
    }
    // Integer family: exact i128 math reproduces the int2/int4/int8
    // in_range overflow rule (an out-of-range sum compares exactly
    // the way PG's clamped answer does).
    let to_i = |v: &Value| -> Result<i128, ExecError> {
        match v {
            Value::SmallInt(i) => Ok(*i as i128),
            Value::Int(i) => Ok(*i as i128),
            Value::BigInt(i) => Ok(*i as i128),
            Value::Numeric(n) => Ok(n.to_f64().round() as i128),
            Value::Text(s) => s.trim().parse::<i128>().map_err(|_| {
                exec_err(
                    "0A000",
                    "RANGE offset requires a numeric ORDER BY expression",
                )
            }),
            _ => Err(exec_err(
                "0A000",
                "RANGE offset requires a numeric ORDER BY expression",
            )),
        }
    };
    let v = to_i(val)?;
    let b = to_i(base)?;
    let o = to_i(&off)?;
    let sum = if sub { b - o } else { b + o };
    Ok(if less { v <= sum } else { v >= sum })
}

/// v2.51: coerce a numeric-family value to f64 for the float
/// in_range family (ints and numerics widen; text parses, like the
/// unknown-literal coercion PG applies at parse time).
pub(crate) fn range_as_f64(v: &Value) -> Result<f64, ExecError> {
    match v {
        Value::SmallInt(i) => Ok(*i as f64),
        Value::Int(i) => Ok(*i as f64),
        Value::BigInt(i) => Ok(*i as f64),
        Value::Float(f) => Ok(*f),
        Value::Float4(f) => Ok(*f as f64),
        Value::Numeric(n) => Ok(n.to_f64()),
        Value::Text(s) => s.trim().parse::<f64>().map_err(|_| {
            exec_err(
                "0A000",
                "RANGE offset requires a numeric ORDER BY expression",
            )
        }),
        _ => Err(exec_err(
            "0A000",
            "RANGE offset requires a numeric ORDER BY expression",
        )),
    }
}

/// v2.51: in_range_float8_float8 (float.c), transcribed: NaN sorts
/// after non-NaN and equals itself; an infinite offset applied
/// against an infinite base in the direction that would produce
/// NaN makes every value in range.
pub(crate) fn in_range_f64(val: f64, base: f64, offset: f64, sub: bool, less: bool) -> bool {
    if val.is_nan() {
        if base.is_nan() {
            return true;
        }
        return !less;
    }
    if base.is_nan() {
        return less;
    }
    if offset.is_infinite() && base.is_infinite() && (if sub { base > 0.0 } else { base < 0.0 }) {
        return true;
    }
    let sum = if sub { base - offset } else { base + offset };
    if less { val <= sum } else { val >= sum }
}

/// v2.51: in_range_numeric_numeric (numeric.c), transcribed: NaN
/// sorts after non-NaN; +Inf offsets and infinite val/base have
/// their own branches before any arithmetic happens.
pub(crate) fn in_range_numeric(
    val: &Numeric,
    base: &Numeric,
    off: &Numeric,
    sub: bool,
    less: bool,
) -> Result<bool, ExecError> {
    use crate::storage::NumericSpecial as Ns;
    if val.special == Ns::NaN {
        return Ok(if base.special == Ns::NaN { true } else { !less });
    }
    if base.special == Ns::NaN {
        return Ok(less);
    }
    if off.special == Ns::PosInf {
        if (sub && base.special == Ns::PosInf) || (!sub && base.special == Ns::NegInf) {
            return Ok(true);
        }
        return Ok(if sub {
            if less {
                val.special == Ns::NegInf
            } else {
                true
            }
        } else if less {
            true
        } else {
            val.special == Ns::PosInf
        });
    }
    if val.special == Ns::PosInf {
        return Ok(if base.special == Ns::PosInf {
            true
        } else {
            !less
        });
    }
    if val.special == Ns::NegInf {
        return Ok(if base.special == Ns::NegInf {
            true
        } else {
            less
        });
    }
    if base.special == Ns::NegInf {
        return Ok(!less);
    }
    if base.special == Ns::PosInf {
        return Ok(less);
    }
    let sum = if sub {
        base.checked_sub(off)
    } else {
        base.checked_add(off)
    }
    .ok_or_else(|| exec_err("22003", "numeric field overflow"))?;
    let c = val.cmp(&sum);
    Ok(if less {
        c != Ordering::Greater
    } else {
        c != Ordering::Less
    })
}

/// v2.51: the temporal in_range family (timestamp.c / date.c):
/// timestamp, timestamptz and date (promoted to midnight timestamps)
/// with interval offsets; time and timetz use only the offset's
/// time field, without wraparound; interval keys add intervals.
/// Infinity rules follow the *_pl_interval_internal helpers: an
/// infinite offset saturates the bound (and the colliding
/// infinity-minus-infinity direction makes every value in range).
pub(crate) fn in_range_temporal(
    val: &Value,
    base: &Value,
    off: &Value,
    sub: bool,
    less: bool,
) -> Result<bool, ExecError> {
    use crate::datetime as dt;
    let iv = match off {
        Value::Interval(iv) => iv.clone(),
        Value::Text(s) => dt::parse_interval(s)
            .map_err(|_| exec_err("0A000", "RANGE offset requires an interval value"))?,
        _ => return Err(exec_err("0A000", "RANGE offset requires an interval value")),
    };
    // PG: a negative interval offset is 22013 (interval_sign < 0);
    // eval_frame_offsets already rejects these, this is defensive.
    if dt::interval_cmp(&iv, &dt::Interval::zero()) == Ordering::Less {
        return Err(exec_err(
            "22013",
            "invalid preceding or following size in window function",
        ));
    }
    match base {
        Value::Interval(b) => {
            let Value::Interval(v) = val else {
                return Err(exec_err(
                    "0A000",
                    "RANGE offset requires an interval ORDER BY expression",
                ));
            };
            let sum = if iv.is_infinity() {
                if (sub && b.is_infinity()) || (!sub && b.is_neg_infinity()) {
                    return Ok(true);
                }
                if sub {
                    dt::Interval::neg_infinity()
                } else {
                    dt::Interval::infinity()
                }
            } else {
                let r = if sub {
                    dt::interval_sub(b, &iv)
                } else {
                    dt::interval_add(b, &iv)
                };
                r.map_err(|e| exec_err("22008", e))?
            };
            let c = dt::interval_cmp(v, &sum);
            Ok(if less {
                c != Ordering::Greater
            } else {
                c != Ordering::Less
            })
        }
        Value::Date(_) | Value::Timestamp(_) | Value::Timestamptz(_) => {
            // Dates promote to midnight timestamps (date.c); the
            // infinity sentinels promote to timestamp infinities.
            let promote = |v: &Value| -> Result<i64, ExecError> {
                match v {
                    Value::Date(d) if *d == dt::DATE_INFINITY => Ok(dt::TS_INFINITY),
                    Value::Date(d) if *d == dt::DATE_NEG_INFINITY => Ok(dt::TS_NEG_INFINITY),
                    Value::Date(d) => Ok((*d as i64) * 86_400_000_000),
                    Value::Timestamp(m) | Value::Timestamptz(m) => Ok(*m),
                    _ => Err(exec_err(
                        "0A000",
                        "RANGE offset requires a temporal ORDER BY expression",
                    )),
                }
            };
            let b = promote(base)?;
            let v = promote(val)?;
            let sum = if iv.is_infinity() {
                if (sub && b == dt::TS_INFINITY) || (!sub && b == dt::TS_NEG_INFINITY) {
                    return Ok(true);
                }
                if sub {
                    dt::TS_NEG_INFINITY
                } else {
                    dt::TS_INFINITY
                }
            } else if b == dt::TS_INFINITY || b == dt::TS_NEG_INFINITY {
                b
            } else {
                let sign = if sub { -1 } else { 1 };
                let r = match base {
                    Value::Timestamptz(_) => dt::timestamptz_add_interval(b, &iv, sign),
                    _ => dt::timestamp_add_interval(b, &iv, sign),
                };
                r.map_err(|e| exec_err("22008", e))?
            };
            Ok(if less { v <= sum } else { v >= sum })
        }
        Value::Time(_) => {
            // date.c in_range_time_interval: months/days of the
            // offset are disregarded (and its negativity test looks
            // only at the time field).
            if iv.micros < 0 {
                return Err(exec_err(
                    "22013",
                    "invalid preceding or following size in window function",
                ));
            }
            let Value::Time(b) = base else {
                unreachable!("base matched Time above")
            };
            let Value::Time(v) = val else {
                return Err(exec_err(
                    "0A000",
                    "RANGE offset requires a temporal ORDER BY expression",
                ));
            };
            let sum: i128 = if sub {
                *b as i128 - iv.micros as i128
            } else {
                *b as i128 + iv.micros as i128
            };
            // PG: an overflowing addition returns `less` outright.
            if !sub && sum > i64::MAX as i128 {
                return Ok(less);
            }
            Ok(if less {
                *v as i128 <= sum
            } else {
                *v as i128 >= sum
            })
        }
        Value::TimeTz(..) => {
            // date.c in_range_timetz_interval: like time, with the
            // base's zone carried onto the sum.
            if iv.micros < 0 {
                return Err(exec_err(
                    "22013",
                    "invalid preceding or following size in window function",
                ));
            }
            let Value::TimeTz(bt, bz) = base else {
                unreachable!("base matched TimeTz above")
            };
            let sum: i128 = if sub {
                *bt as i128 - iv.micros as i128
            } else {
                *bt as i128 + iv.micros as i128
            };
            if !sub && sum > i64::MAX as i128 {
                return Ok(less);
            }
            let sumv = Value::TimeTz(sum as i64, *bz);
            let c = compare_values(val, &sumv, false, None)?;
            Ok(if less {
                c != Ordering::Greater
            } else {
                c != Ordering::Less
            })
        }
        _ => Err(exec_err(
            "0A000",
            "RANGE offset requires a temporal ORDER BY expression",
        )),
    }
}

/// v0.64: for each spec, the index of the earliest spec in the slice
/// that shares its exact `(partition_by, order_by)` signature (its own
/// index if none does). `func`/`args`/`frame` play no part in either a
/// window's row-partitioning or its within-partition ordering, so every
/// window function built on the same `PARTITION BY .. ORDER BY ..` —
/// e.g. `row_number()`/`sum()`/`count(*)` all `OVER (PARTITION BY dept
/// ORDER BY id)` in one SELECT list, the common "running report" shape —
/// shares one signature and needs that grouping computed exactly once.
pub(crate) fn window_group_reps(specs: &[ExecWindow]) -> Vec<usize> {
    let mut reps = Vec::with_capacity(specs.len());
    for (i, s) in specs.iter().enumerate() {
        let rep = specs[..i]
            .iter()
            .position(|p| p.partition_by == s.partition_by && p.order_by == s.order_by)
            .unwrap_or(i);
        reps.push(rep);
    }
    reps
}

/// v0.10: gather window inputs (partition keys, order keys, argument
/// values) for the non-aggregated case: one entry per filtered row.
pub(crate) fn gather_window_inputs_plain(
    q: &mut Q,
    outer: &[Scope],
    schema: &[QCol],
    rows: &[QRow],
    specs: &[ExecWindow],
) -> Result<Vec<WindowInput>, ExecError> {
    let reps = window_group_reps(specs);
    let mut out: Vec<WindowInput> = Vec::with_capacity(specs.len());
    for (i, spec) in specs.iter().enumerate() {
        // v2.39: frame offsets are evaluated once per spec (PG19
        // EvalWindowFrameOffset), with the first row's scope.
        let (off_start, off_end) = {
            let empty_cells = Row::new(Vec::new());
            let first = rows.first().map(|r| &r.cells).unwrap_or(&empty_cells);
            let frame0 = Scope {
                schema,
                row: first,
                prov: None,
            };
            let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            scopes.extend_from_slice(outer);
            scopes.push(frame0);
            eval_frame_offsets(q, &scopes, spec)?
        };
        // v2.51: a lazy (volatile/subplan) first argument is not
        // evaluated here at all — PG19 evaluates it per seek during
        // the WindowAgg scan (see WindowInput::lazy_arg0); the
        // gather stores NULL placeholders for it.
        let lazy0 = spec_lazy_arg0(&q.eng.db, spec);
        if reps[i] != i {
            // v0.64: this spec's (partition_by, order_by) is exactly
            // `specs[reps[i]]`'s — that earlier `WindowInput` already
            // holds the identical per-row values (same exprs, same
            // rows, same row order), so only this spec's own argument
            // values need evaluating here.
            let part_keys = out[reps[i]].part_keys.clone();
            let order_keys = out[reps[i]].order_keys.clone();
            let mut arg_vals = Vec::with_capacity(rows.len());
            // v1.29: per-row FILTER values for this spec's own window
            // function (the rep's filter values do not apply).
            let mut filter_vals = Vec::with_capacity(rows.len());
            for r in rows {
                let frame = Scope {
                    schema,
                    row: &r.cells,
                    prov: None,
                };
                let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
                scopes.extend_from_slice(outer);
                scopes.push(frame);
                let mut av = Vec::with_capacity(spec.args.len());
                for (ai, a) in spec.args.iter().enumerate() {
                    if lazy0 && ai == 0 {
                        av.push(Value::Null);
                    } else if matches!(a, Expr::Func { name: mn, args: ma } if mn == "__agg_star" && ma.is_empty())
                    {
                        // v2.59: `agg(*)` marker — a dummy value;
                        // the fold of a (*) aggregate ignores it.
                        av.push(Value::Int(1));
                    } else {
                        av.push(eval_expr(q, &scopes, a)?);
                    }
                }
                arg_vals.push(av);
                filter_vals.push(match &spec.filter {
                    Some(f) => check_bool(eval_expr(q, &scopes, f)?, "FILTER")?,
                    None => true,
                });
            }
            out.push(WindowInput {
                part_keys,
                order_keys,
                arg_vals,
                filter_vals,
                off_start,
                off_end,
                lazy_arg0: lazy0,
            });
            continue;
        }
        // Original per-row evaluation order, unchanged: partition keys,
        // then order keys, then argument values, for every row in turn.
        let mut part_keys = Vec::with_capacity(rows.len());
        let mut order_keys = Vec::with_capacity(rows.len());
        let mut arg_vals = Vec::with_capacity(rows.len());
        // v1.29: per-row FILTER values (true for all rows when absent).
        let mut filter_vals = Vec::with_capacity(rows.len());
        for r in rows {
            let frame = Scope {
                schema,
                row: &r.cells,
                prov: None,
            };
            let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            scopes.extend_from_slice(outer);
            scopes.push(frame);
            // Window inputs cannot contain window functions (validated)
            // or aggregates (that would make this an aggregate query).
            let mut pk = Vec::with_capacity(spec.partition_by.len());
            for p in &spec.partition_by {
                pk.push(eval_expr(q, &scopes, p)?);
            }
            let mut ok = Vec::with_capacity(spec.order_by.len());
            for o in &spec.order_by {
                ok.push(eval_expr(q, &scopes, &o.expr)?);
            }
            let mut av = Vec::with_capacity(spec.args.len());
            for (ai, a) in spec.args.iter().enumerate() {
                if lazy0 && ai == 0 {
                    av.push(Value::Null);
                } else if matches!(a, Expr::Func { name: mn, args: ma } if mn == "__agg_star" && ma.is_empty())
                {
                    // v2.59: `agg(*)` marker dummy (see above).
                    av.push(Value::Int(1));
                } else {
                    av.push(eval_expr(q, &scopes, a)?);
                }
            }
            part_keys.push(pk);
            order_keys.push(ok);
            arg_vals.push(av);
            filter_vals.push(match &spec.filter {
                Some(f) => check_bool(eval_expr(q, &scopes, f)?, "FILTER")?,
                None => true,
            });
        }
        out.push(WindowInput {
            part_keys,
            order_keys,
            arg_vals,
            filter_vals,
            off_start,
            off_end,
            lazy_arg0: lazy0,
        });
    }
    Ok(out)
}

/// v2.51: the row order PG19's executor emits for a window query
/// with no outer ORDER BY: the (last) WindowAgg streams its input
/// in the window clause's sort order, so partitions appear in
/// partition-key order (ASC NULLS LAST per key) and rows within a
/// partition in window ORDER BY order. Observable through
/// LIMIT/OFFSET. Returns the permutation of input-row indices, or
/// None when it cannot be derived (caller keeps input order).
pub(crate) fn window_emission_perm(
    windows: &[ExecWindow],
    inputs: &[WindowInput],
    nrows: usize,
) -> Option<Vec<usize>> {
    let spec = windows.last()?;
    let input = inputs.last()?;
    let parts = window_partitions(spec, input).ok()?;
    // Each partition's key values, taken from its first row.
    let mut part_keys: Vec<&Vec<Value>> = Vec::with_capacity(parts.len());
    for p in &parts {
        part_keys.push(&input.part_keys[*p.first()?]);
    }
    let mut order: Vec<usize> = (0..parts.len()).collect();
    for i in 1..order.len() {
        let mut j = i;
        while j > 0 {
            let (ka, kb) = (part_keys[order[j - 1]], part_keys[order[j]]);
            let mut gt = false;
            for (a, b) in ka.iter().zip(kb.iter()) {
                match compare_values(a, b, false, None) {
                    Ok(Ordering::Greater) => {
                        gt = true;
                        break;
                    }
                    Ok(Ordering::Equal) => continue,
                    Ok(Ordering::Less) => break,
                    Err(_) => return None,
                }
            }
            if !gt {
                break;
            }
            order.swap(j - 1, j);
            j -= 1;
        }
    }
    let mut perm = Vec::with_capacity(nrows);
    for pi in order {
        perm.extend_from_slice(&parts[pi]);
    }
    if perm.len() != nrows {
        return None;
    }
    Some(perm)
}

/// v0.10: gather window inputs for the aggregated case: one entry per
/// group, evaluated with the group's context (aggregates and GROUP BY
/// keys via `eval_grouped`).
pub(crate) fn gather_window_inputs_grouped(
    q: &mut Q,
    outer: &[Scope],
    schema: &[QCol],
    rows: &[QRow],
    groups: &[(Vec<Value>, Vec<usize>)],
    // v0.10: indices of groups surviving HAVING (windows see only these,
    // like Postgres).
    surviving: &[usize],
    group_by: &[Expr],
    specs: &[ExecWindow],
) -> Result<Vec<WindowInput>, ExecError> {
    let reps = window_group_reps(specs);
    let mut out: Vec<WindowInput> = Vec::with_capacity(specs.len());
    for (i, spec) in specs.iter().enumerate() {
        // v2.39: frame offsets evaluated once per spec, with the
        // first surviving group's first-row scope.
        let (off_start, off_end) = {
            let empty_cells = Row::new(Vec::new());
            let first: &[Value] = match surviving.first() {
                Some(&gi) => match groups[gi].1.first() {
                    Some(&ri) => &rows[ri].cells,
                    None => &empty_cells,
                },
                None => &empty_cells,
            };
            let frame0 = Scope {
                schema,
                row: first,
                prov: None,
            };
            let mut scopes: Vec<Scope> = Vec::with_capacity(outer.len() + 1);
            scopes.extend_from_slice(outer);
            scopes.push(frame0);
            eval_frame_offsets(q, &scopes, spec)?
        };
        if reps[i] != i {
            // v0.64: see the identical dedup in gather_window_inputs_plain.
            let part_keys = out[reps[i]].part_keys.clone();
            let order_keys = out[reps[i]].order_keys.clone();
            let mut arg_vals = Vec::with_capacity(surviving.len());
            // v1.29: per-group FILTER values for this spec's own window
            // function.
            let mut filter_vals = Vec::with_capacity(surviving.len());
            for &gi in surviving {
                let (key_vals, idxs) = &groups[gi];
                let first: &[Value] = match idxs.first() {
                    Some(&i) => &rows[i].cells,
                    None => &[],
                };
                let gscope = Scope {
                    schema,
                    row: first,
                    prov: None,
                };
                let mut av = Vec::with_capacity(spec.args.len());
                for a in &spec.args {
                    // v2.59: `agg(*)` marker dummy (see the plain
                    // gather above).
                    if matches!(a, Expr::Func { name: mn, args: ma } if mn == "__agg_star" && ma.is_empty())
                    {
                        av.push(Value::Int(1));
                        continue;
                    }
                    av.push(eval_grouped(
                        q, outer, gscope, schema, rows, idxs, key_vals, group_by, a,
                    )?);
                }
                arg_vals.push(av);
                filter_vals.push(match &spec.filter {
                    Some(f) => check_bool(
                        eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, f)?,
                        "FILTER",
                    )?,
                    None => true,
                });
            }
            out.push(WindowInput {
                part_keys,
                order_keys,
                arg_vals,
                filter_vals,
                off_start,
                off_end,
                lazy_arg0: false,
            });
            continue;
        }
        let mut part_keys = Vec::with_capacity(surviving.len());
        let mut order_keys = Vec::with_capacity(surviving.len());
        let mut arg_vals = Vec::with_capacity(surviving.len());
        // v1.29: per-group FILTER values (true for all groups when
        // absent).
        let mut filter_vals = Vec::with_capacity(surviving.len());
        for &gi in surviving {
            let (key_vals, idxs) = &groups[gi];
            let first: &[Value] = match idxs.first() {
                Some(&i) => &rows[i].cells,
                None => &[],
            };
            let gscope = Scope {
                schema,
                row: first,
                prov: None,
            };
            let mut pk = Vec::with_capacity(spec.partition_by.len());
            for p in &spec.partition_by {
                pk.push(eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, p,
                )?);
            }
            let mut ok = Vec::with_capacity(spec.order_by.len());
            for o in &spec.order_by {
                ok.push(eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, &o.expr,
                )?);
            }
            let mut av = Vec::with_capacity(spec.args.len());
            for a in &spec.args {
                av.push(eval_grouped(
                    q, outer, gscope, schema, rows, idxs, key_vals, group_by, a,
                )?);
            }
            part_keys.push(pk);
            order_keys.push(ok);
            arg_vals.push(av);
            filter_vals.push(match &spec.filter {
                Some(f) => check_bool(
                    eval_grouped(q, outer, gscope, schema, rows, idxs, key_vals, group_by, f)?,
                    "FILTER",
                )?,
                None => true,
            });
        }
        out.push(WindowInput {
            part_keys,
            order_keys,
            arg_vals,
            filter_vals,
            off_start,
            off_end,
            lazy_arg0: false,
        });
    }
    Ok(out)
}

/// v0.10: compute every window's value vector and install the query's
/// window context.
pub(crate) fn install_windows(
    q: &mut Q,
    specs: &[ExecWindow],
    inputs: &[WindowInput],
    lazy: Option<&LazyWindowCtx>,
) -> Result<(), ExecError> {
    let reps = window_group_reps(specs);
    // v0.64: the partition/order grouping (`window_partitions`) is a
    // pure function of `input.part_keys`/`input.order_keys` and
    // `spec.order_by` — identical for every spec sharing a rep, so it's
    // computed once per rep and reused, cached by rep index.
    let mut partitions_cache: Vec<Option<Vec<Vec<usize>>>> = vec![None; specs.len()];
    let mut values = Vec::with_capacity(specs.len());
    for (i, (spec, input)) in specs.iter().zip(inputs.iter()).enumerate() {
        let rep = reps[i];
        if partitions_cache[rep].is_none() {
            partitions_cache[rep] = Some(window_partitions(&specs[rep], &inputs[rep])?);
        }
        let partitions = partitions_cache[rep].as_ref().unwrap();
        values.push(compute_window_values(q, spec, input, partitions, lazy)?);
    }
    q.wctx = Some(WindowCtx { values, row: 0 });
    Ok(())
}

/// v0.64: partition `input`'s rows by `spec.partition_by` and, within
/// each partition, order them by `spec.order_by` (stable: ties keep
/// input order). Returns each partition's row indices, in that order.
///
/// A pure function of `input.part_keys`/`input.order_keys` and
/// `spec.order_by` alone — `func`/`args`/`frame` never enter into it —
/// so `install_windows` computes it once per distinct `(partition_by,
/// order_by)` signature and shares the result across every window spec
/// built on that signature, instead of rebuilding the same `HashMap`
/// grouping and re-running the same partition sort once per spec.
pub(crate) fn window_partitions(
    spec: &ExecWindow,
    input: &WindowInput,
) -> Result<Vec<Vec<usize>>, ExecError> {
    let nrows = input.part_keys.len();
    if nrows == 0 {
        return Ok(Vec::new());
    }
    // v2.51: PG19 feeds WindowAgg from a Sort node keyed by
    // (PARTITION BY keys, ORDER BY keys) over the WHOLE input, and
    // partitions are consecutive runs of that sorted stream. The
    // sort is the Bentley–McIlroy qsort of sort_template.h — NOT a
    // stable sort — and the permutation it gives peer rows is
    // observable through first_value/last_value/nth_value/lead/lag,
    // row_number and EXCLUDE clauses (the PG19 regression
    // expectations encode it). Sorting per-partition instead
    // produces different peer permutations whenever a partition's
    // peers interleave with other partitions in the global sort,
    // so sort globally with `pg_qsort_range` and group consecutive
    // rows by partition key.
    let mut idxs: Vec<usize> = (0..nrows).collect();
    {
        let mut err: Option<ExecError> = None;
        let part_keys = &input.part_keys;
        let order_keys = &input.order_keys;
        let order_by = &spec.order_by;
        let mut cmp = |a: usize, b: usize| -> Ordering {
            if err.is_some() {
                return Ordering::Equal;
            }
            // Partition keys first (plain ASC, NULLS LAST — PG's
            // sort-key defaults for PARTITION BY).
            for (x, y) in part_keys[a].iter().zip(part_keys[b].iter()) {
                match compare_values(x, y, false, None) {
                    Ok(Ordering::Equal) => continue,
                    Ok(o) => return o,
                    Err(e) => {
                        err = Some(e);
                        return Ordering::Equal;
                    }
                }
            }
            match compare_window_keys(&order_keys[a], &order_keys[b], order_by) {
                Ok(o) => o,
                Err(e) => {
                    err = Some(e);
                    Ordering::Equal
                }
            }
        };
        pg_qsort_range(&mut idxs, 0, nrows, &mut cmp);
        if let Some(e) = err {
            return Err(e);
        }
    }
    // Group consecutive rows whose partition keys compare equal
    // (PG's partition boundary is the sort comparison, so values
    // that compare equal — e.g. numeric 1.0 and 1.00 — share a
    // partition even if their encodings differ).
    let mut partitions: Vec<Vec<usize>> = Vec::new();
    for i in idxs {
        let same = match partitions.last() {
            Some(last) => {
                let j = last[0];
                input.part_keys[i]
                    .iter()
                    .zip(input.part_keys[j].iter())
                    .all(|(x, y)| matches!(compare_values(x, y, false, None), Ok(Ordering::Equal)))
            }
            None => false,
        };
        if same {
            partitions.last_mut().unwrap().push(i);
        } else {
            partitions.push(vec![i]);
        }
    }
    Ok(partitions)
}

/// v2.51: PG19's qsort (src/include/lib/sort_template.h, the
/// Bentley–McIlroy variant with the presorted-input check and
/// recurse-on-the-smaller-side tail iteration), transcribed exactly.
/// Sorts `a[lo .. lo + n]`; `cmp` compares two *elements* (here: input
/// row indices, compared by their window order keys). The permutation
/// of equal elements matches PG19's tuplesort bit for bit, which the
/// window regression expectations depend on (see window_partitions).
pub(crate) fn pg_qsort_range(
    a: &mut [usize],
    mut lo: usize,
    mut n: usize,
    cmp: &mut dyn FnMut(usize, usize) -> Ordering,
) {
    fn med3(
        a: &[usize],
        i: usize,
        j: usize,
        k: usize,
        cmp: &mut dyn FnMut(usize, usize) -> Ordering,
    ) -> usize {
        if cmp(a[i], a[j]) == Ordering::Less {
            if cmp(a[j], a[k]) == Ordering::Less {
                j
            } else if cmp(a[i], a[k]) == Ordering::Less {
                k
            } else {
                i
            }
        } else if cmp(a[j], a[k]) == Ordering::Greater {
            j
        } else if cmp(a[i], a[k]) == Ordering::Less {
            i
        } else {
            k
        }
    }
    loop {
        if n < 7 {
            if n < 2 {
                return;
            }
            // Insertion sort (the C code's n < 7 branch).
            for pm in lo + 1..lo + n {
                let mut pl = pm;
                while pl > lo && cmp(a[pl - 1], a[pl]) == Ordering::Greater {
                    a.swap(pl, pl - 1);
                    pl -= 1;
                }
            }
            return;
        }
        // Presorted check (PG's addition to Bentley–McIlroy).
        let mut presorted = true;
        for pm in lo + 1..lo + n {
            if cmp(a[pm - 1], a[pm]) == Ordering::Greater {
                presorted = false;
                break;
            }
        }
        if presorted {
            return;
        }
        let mut pm = lo + n / 2;
        if n > 7 {
            let mut pl = lo;
            let mut pn = lo + n - 1;
            if n > 40 {
                let d = n / 8;
                pl = med3(a, pl, pl + d, pl + 2 * d, cmp);
                pm = med3(a, pm - d, pm, pm + d, cmp);
                pn = med3(a, pn - 2 * d, pn - d, pn, cmp);
            }
            pm = med3(a, pl, pm, pn, cmp);
        }
        a.swap(lo, pm);
        let mut pa = lo + 1;
        let mut pb = lo + 1;
        let mut pc = lo + n - 1;
        let mut pd = lo + n - 1;
        loop {
            while pb <= pc {
                let r = cmp(a[pb], a[lo]);
                if r == Ordering::Greater {
                    break;
                }
                if r == Ordering::Equal {
                    a.swap(pa, pb);
                    pa += 1;
                }
                pb += 1;
            }
            while pb <= pc {
                let r = cmp(a[pc], a[lo]);
                if r == Ordering::Less {
                    break;
                }
                if r == Ordering::Equal {
                    a.swap(pc, pd);
                    pd -= 1;
                }
                pc -= 1;
            }
            if pb > pc {
                break;
            }
            a.swap(pb, pc);
            pb += 1;
            pc -= 1;
        }
        let pn = lo + n;
        let d = std::cmp::min(pa - lo, pb - pa);
        for i in 0..d {
            a.swap(lo + i, pb - d + i);
        }
        let d = std::cmp::min(pd - pc, pn - pd - 1);
        for i in 0..d {
            a.swap(pb + i, pn - d + i);
        }
        let d1 = pb - pa;
        let d2 = pd - pc;
        if d1 <= d2 {
            // Recurse on the left partition, iterate on the right.
            pg_qsort_range(a, lo, d1, cmp);
            lo = pn - d2;
            n = d2;
        } else {
            // Recurse on the right partition, iterate on the left.
            pg_qsort_range(a, pn - d2, d2, cmp);
            n = d1;
        }
    }
}

/// v0.10: compute one window's value for every input row, given its
/// (possibly shared — see `window_partitions`) partitioning.
pub(crate) fn compute_window_values(
    q: &mut Q,
    spec: &ExecWindow,
    input: &WindowInput,
    partitions: &[Vec<usize>],
    lazy: Option<&LazyWindowCtx>,
) -> Result<Vec<Value>, ExecError> {
    let nrows = input.arg_vals.len();
    let mut result = vec![Value::Null; nrows];
    for idxs in partitions {
        let vals = compute_partition(q, spec, input, idxs, lazy)?;
        for (j, &row_idx) in idxs.iter().enumerate() {
            result[row_idx] = vals[j].clone();
        }
    }
    Ok(result)
}

/// v0.63: true when `resolve_frame` is guaranteed to return `s == 0`
/// for *every* row of this partition (so the frame only ever grows as
/// the row position increases, never shrinks — what makes an
/// incremental, append-only accumulator safe in `compute_partition`).
///
/// `WindowFrame::Default` always qualifies: its effective start is
/// `UNBOUNDED PRECEDING` whether or not there's an ORDER BY, and its
/// bounds never carry a numeric offset. For an explicit `ROWS` frame,
/// `rows_bound(UnboundedPreceding, ..)` is `0` regardless of the end
/// bound (it's a pure position computation). For an explicit `RANGE`
/// frame, the same holds *unless* there's an ORDER BY and the end bound
/// has a numeric offset (`resolve_frame`'s "RANGE with offsets" branch
/// finds `s` by scanning for the first row whose order key clears the
/// offset interval, which can be > 0, or even skip past a leading NULL
/// order key — not a guaranteed `0`).
pub(crate) fn frame_start_is_unbounded_preceding(spec: &ExecWindow) -> bool {
    match &spec.frame {
        WindowFrame::Default => true,
        WindowFrame::Rows { start, .. } => matches!(start, FrameBound::UnboundedPreceding),
        // v1.31: GROUPS + UNBOUNDED PRECEDING also starts every frame at
        // row 0, so the cumulative fast paths stay valid.
        WindowFrame::Groups { start, .. } => matches!(start, FrameBound::UnboundedPreceding),
        WindowFrame::Range { start, end } => {
            matches!(start, FrameBound::UnboundedPreceding)
                && (spec.order_by.is_empty() || !has_offset_bound(end))
        }
    }
}

/// v0.63: the single `NumCat` every non-NULL value of the partition's
/// `sum()` argument belongs to, if and only if they're all exact
/// integers (`SmallInt`/`Int`/`BigInt` — never `Numeric`/`Float4`/
/// `Float`, whose incremental-sum arithmetic isn't attempted here).
/// A `sum_vals` fold over any sub-range of a partition this returns
/// `Some` for always picks the same result category (`sum_vals`'s `cat`
/// is a `max()` over exactly the exact-integer variants), so an `i128`
/// running accumulator reproduces it exactly, row by row.
pub(crate) fn partition_sum_int_cat(input: &WindowInput, idxs: &[usize]) -> Option<NumCat> {
    let mut cat: Option<NumCat> = None;
    for &i in idxs {
        let c = match input.arg_vals[i].first()? {
            Value::Null => continue,
            Value::SmallInt(_) => NumCat::Small,
            Value::Int(_) => NumCat::Int,
            Value::BigInt(_) => NumCat::Big,
            _ => return None,
        };
        cat = Some(cat.map_or(c, |prev| prev.max(c)));
    }
    cat
}

/// v0.10: compute a window function over one ordered partition.
/// `idxs` are input-row indices in partition order; returns one value
/// per position.
pub(crate) fn compute_partition(
    q: &mut Q,
    spec: &ExecWindow,
    input: &WindowInput,
    idxs: &[usize],
    lazy: Option<&LazyWindowCtx>,
) -> Result<Vec<Value>, ExecError> {
    let n = idxs.len();
    let mut out = vec![Value::Null; n];
    // Peer groups (for rank/dense_rank and RANGE): consecutive rows
    // with equal order keys.
    let mut peer_id = vec![0usize; n];
    if !spec.order_by.is_empty() && n > 0 {
        let mut p = 0;
        for i in 1..n {
            if !window_keys_equal(&input.order_keys[idxs[i]], &input.order_keys[idxs[i - 1]]) {
                p += 1;
            }
            peer_id[i] = p;
        }
    }
    // Bolt: shared across every `resolve_frame` call below (only one
    // of the match arms' `for j in 0..n` loops runs per call, always
    // in increasing `j` order), so a RANGE-offset frame's head/tail
    // scan can resume where the previous row left off instead of
    // rescanning the partition from 0 each time.
    let mut range_cursor = RangeFrameCursor::new();
    let arg = |pos: usize, k: usize| -> Value {
        input
            .arg_vals
            .get(idxs[pos])
            .and_then(|v| v.get(k))
            .cloned()
            .unwrap_or(Value::Null)
    };
    // v2.51: like `arg`, but for a lazy first argument (volatile or
    // subplan-bearing — see WindowInput::lazy_arg0) the value is
    // evaluated fresh against the target row's scope on every
    // access, exactly as PG19's WinGetFuncArg* seeks re-evaluate
    // when the not-null info cache is disabled. The navigation
    // arms' access patterns are sequential single evaluations in
    // scan order, so routing their reads through here reproduces
    // PG19's evaluation counts (observable via nextval).
    let mut arg_eval = |pos: usize, k: usize| -> Result<Value, ExecError> {
        if input.lazy_arg0 && k == 0 {
            if let Some(ctx) = lazy {
                let row = &ctx.rows[idxs[pos]];
                let frame = Scope {
                    schema: ctx.schema,
                    row: &row.cells,
                    prov: None,
                };
                let mut scopes: Vec<Scope> = Vec::with_capacity(ctx.outer.len() + 1);
                scopes.extend_from_slice(ctx.outer);
                scopes.push(frame);
                return eval_expr(q, &scopes, &spec.args[0]);
            }
        }
        Ok(arg(pos, k))
    };
    match &spec.func {
        WindowFunc::RowNumber => {
            for (j, v) in out.iter_mut().enumerate() {
                *v = Value::BigInt(j as i64 + 1);
            }
        }
        WindowFunc::Rank => {
            for j in 0..n {
                // 1 + rows before the first peer.
                let mut first = j;
                while first > 0 && peer_id[first - 1] == peer_id[j] {
                    first -= 1;
                }
                out[j] = Value::BigInt(first as i64 + 1);
            }
        }
        WindowFunc::DenseRank => {
            for j in 0..n {
                out[j] = Value::BigInt(peer_id[j] as i64 + 1);
            }
        }
        // v2.39: PG19 window_percent_rank / window_cume_dist —
        // (rank - 1) / (partition rows - 1), and (rows preceding or
        // peer) / partition rows, both float8.
        WindowFunc::PercentRank => {
            for j in 0..n {
                out[j] = if n <= 1 {
                    Value::Float(0.0)
                } else {
                    // First position of j's peer group = rank - 1.
                    let mut first = j;
                    while first > 0 && peer_id[first - 1] == peer_id[j] {
                        first -= 1;
                    }
                    Value::Float(first as f64 / (n - 1) as f64)
                };
            }
        }
        WindowFunc::CumeDist => {
            for j in 0..n {
                // Last position of j's peer group, +1 = NP.
                let mut last = j;
                while last + 1 < n && peer_id[last + 1] == peer_id[j] {
                    last += 1;
                }
                out[j] = Value::Float((last + 1) as f64 / n as f64);
            }
        }
        WindowFunc::Ntile => {
            let k_val = arg(0, 0);
            // v2.51: PG19 window_ntile — a NULL argument (evaluated
            // once, on the partition's first row) makes every row's
            // result NULL, per spec; it is not an error.
            if matches!(k_val, Value::Null) {
                return Ok(out);
            }
            let k = match k_val {
                Value::SmallInt(i) => i.max(0) as usize,
                Value::Int(i) => i.max(0) as usize,
                Value::BigInt(i) => i.max(0) as usize,
                _ => return Err(exec_err("22003", "ntile argument must be an integer")),
            };
            if k == 0 {
                return Err(exec_err("22003", "ntile argument must be positive"));
            }
            // As evenly as possible, larger buckets first (Postgres).
            let base = n / k;
            let rem = n % k;
            let mut pos = 0;
            for b in 0..k {
                let size = base + if b < rem { 1 } else { 0 };
                for _ in 0..size {
                    if pos < n {
                        out[pos] = Value::Int((b + 1) as i64);
                    }
                    pos += 1;
                }
            }
        }
        WindowFunc::Lag | WindowFunc::Lead => {
            let is_lag = matches!(spec.func, WindowFunc::Lag);
            // v2.39: IGNORE NULLS — the offset counts non-NULL values
            // (PG19 nodeWindowAgg.c WinGetFuncArgInPartition with
            // relpos counting only non-null rows).
            let ignore_nulls = spec.null_treatment == NullTreatment::Ignore;
            for j in 0..n {
                let off_val = if input.arg_vals.get(idxs[j]).map(|v| v.len()).unwrap_or(0) > 1 {
                    arg(j, 1)
                } else {
                    Value::Int(1)
                };
                // v2.51: PG19 leadlag_common — a NULL offset makes
                // the result NULL (not an error), and a negative
                // offset simply navigates in the opposite direction
                // (lead with offset -1 behaves as lag with offset 1).
                if matches!(off_val, Value::Null) {
                    out[j] = Value::Null;
                    continue;
                }
                let off: i64 = match off_val {
                    Value::SmallInt(i) => i as i64,
                    Value::Int(i) => i as i64,
                    Value::BigInt(i) => i,
                    _ => return Err(exec_err("22003", "lag/lead offset must be an integer")),
                };
                let default = if input.arg_vals.get(idxs[j]).map(|v| v.len()).unwrap_or(0) > 2 {
                    arg(j, 2)
                } else {
                    Value::Null
                };
                // v2.51: the signed displacement PG computes with
                // (lag: -off, lead: +off); a negative user offset
                // flips the navigation direction.
                let relpos: i64 = if is_lag { -off } else { off };
                if ignore_nulls && relpos == 0 {
                    // PG19 nodeWindowAgg.c: null treatment is disabled
                    // for relpos == 0 — the current row's own value is
                    // returned, NULL or not.
                    out[j] = arg_eval(j, 0)?;
                    continue;
                }
                if ignore_nulls {
                    // Walk strictly away from j in the navigation
                    // direction, counting only rows whose value is
                    // non-NULL; the |relpos|-th such row supplies the
                    // value (the current row's own nullness is
                    // irrelevant — PG counts preceding/following
                    // non-null rows).
                    let step: i64 = relpos.signum();
                    let want: i64 = relpos.abs();
                    let mut seen: i64 = 0;
                    let mut found: Option<Value> = None;
                    let mut p = j as i64 + step;
                    while p >= 0 && (p as usize) < n {
                        let v = arg_eval(p as usize, 0)?;
                        if !matches!(v, Value::Null) {
                            seen += 1;
                            if seen == want {
                                found = Some(v);
                                break;
                            }
                        }
                        p += step;
                    }
                    out[j] = found.unwrap_or(default);
                    continue;
                }
                let target = (j as i64) + relpos;
                out[j] = if target >= 0 && (target as usize) < n {
                    arg_eval(target as usize, 0)?
                } else {
                    default
                };
            }
        }
        WindowFunc::FirstValue => {
            // v2.39: IGNORE NULLS additionally skips NULL-valued rows.
            let ignore_nulls = spec.null_treatment == NullTreatment::Ignore;
            for j in 0..n {
                let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                // v1.31: PG19 `WindowGetFuncArgInFrame` HEAD adjustment —
                // the first *non-excluded* row of the frame.
                let mut v = Value::Null;
                if s <= e {
                    for p in s..=e {
                        if !frame_excluded(&spec.exclusion, &peer_id, j, p) {
                            let cand = arg_eval(p, 0)?;
                            if ignore_nulls && matches!(cand, Value::Null) {
                                continue;
                            }
                            v = cand;
                            break;
                        }
                    }
                }
                out[j] = v;
            }
        }
        WindowFunc::LastValue => {
            let ignore_nulls = spec.null_treatment == NullTreatment::Ignore;
            for j in 0..n {
                let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                // v1.31: PG19 TAIL adjustment — the last non-excluded
                // row of the frame.
                let mut v = Value::Null;
                if s <= e {
                    for p in (s..=e).rev() {
                        if !frame_excluded(&spec.exclusion, &peer_id, j, p) {
                            let cand = arg_eval(p, 0)?;
                            if ignore_nulls && matches!(cand, Value::Null) {
                                continue;
                            }
                            v = cand;
                            break;
                        }
                    }
                }
                out[j] = v;
            }
        }
        WindowFunc::NthValue => {
            let ignore_nulls = spec.null_treatment == NullTreatment::Ignore;
            for j in 0..n {
                let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                // v2.51: PG19 window_nth_value — the offset argument
                // is evaluated per row (WinGetFuncArgCurrent) BEFORE
                // the frame is consulted: NULL yields a NULL result,
                // and nth <= 0 is 22003 "argument of nth_value must
                // be greater than zero" even for an empty frame.
                let nth = match arg_eval(j, 1)? {
                    Value::SmallInt(i) => i as i64,
                    Value::Int(i) => i as i64,
                    Value::BigInt(i) => i,
                    Value::Null => {
                        out[j] = Value::Null;
                        continue;
                    }
                    _ => return Err(exec_err("22003", "nth_value argument must be an integer")),
                };
                if nth <= 0 {
                    return Err(exec_err(
                        "22003",
                        "argument of nth_value must be greater than zero",
                    ));
                }
                // v1.31: PG19 HEAD adjustment — the nth non-excluded row
                // of the frame. v2.39: with IGNORE NULLS, only
                // non-NULL rows count toward n.
                let mut v = Value::Null;
                if nth >= 1 && s <= e {
                    let mut seen = 0i64;
                    for p in s..=e {
                        if frame_excluded(&spec.exclusion, &peer_id, j, p) {
                            continue;
                        }
                        let cand = arg_eval(p, 0)?;
                        if ignore_nulls && matches!(cand, Value::Null) {
                            continue;
                        }
                        seen += 1;
                        if seen == nth {
                            v = cand;
                            break;
                        }
                    }
                }
                out[j] = v;
            }
        }
        WindowFunc::Agg(f) => {
            // count(*) counts rows (NULLs included); other aggregates
            // skip NULL inputs, like their grouped counterparts.
            let count_star = *f == AggFunc::Count && spec.args.is_empty();
            // v1.29: FILTER skips input rows per-frame (PG19
            // nodeWindowAgg.c "Skip anything FILTERed out"), which
            // disables the cumulative fast paths below — they cannot
            // observe the per-row skip.
            let has_filter = spec.filter.is_some();
            let filt = |p: usize| -> bool {
                has_filter && !input.filter_vals.get(idxs[p]).copied().unwrap_or(true)
            };
            // v1.31: frame exclusion skips rows per-frame (PG19
            // nodeWindowAgg.c `row_is_in_frame`); composes with FILTER.
            // The excluded set varies with the current row j (EXCLUDE
            // CURRENT ROW drops a different row per j; EXCLUDE
            // GROUP/TIES drop j's own group), so exclusion disables the
            // cumulative fast paths below like FILTER does — row j+1
            // cannot reuse row j's accumulator.
            let has_exclusion = !matches!(spec.exclusion, FrameExclusion::NoOthers);
            let excl = |j: usize, p: usize| -> bool {
                has_exclusion && frame_excluded(&spec.exclusion, &peer_id, j, p)
            };
            // v0.63: `resolve_frame` proves `s` is always 0 whenever the
            // frame's start bound is UNBOUNDED PRECEDING (the implicit
            // default frame an ORDER BY window gets, and the most common
            // real one) — the frame then only ever grows as `j`
            // increases, so count(*)/count(x)/sum(exact int) can be
            // accumulated once instead of re-scanned from position 0 on
            // every row (was O(n) per row, O(n^2) per partition).
            let cumulative =
                frame_start_is_unbounded_preceding(spec) && !has_filter && !has_exclusion;
            let sum_int_cat = if cumulative && *f == AggFunc::Sum && spec.args.len() == 1 {
                partition_sum_int_cat(input, idxs)
            } else {
                None
            };
            if count_star {
                // Closed form: the frame's size needs no row data.
                // v1.29: with FILTER, count only the passing rows.
                // v1.31: with EXCLUDE, count only the non-excluded rows.
                for j in 0..n {
                    let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                    let c = if s <= e {
                        (s..=e).filter(|&p| !filt(p) && !excl(j, p)).count() as i64
                    } else {
                        0
                    };
                    out[j] = Value::BigInt(c);
                }
            } else if cumulative && *f == AggFunc::Count {
                let mut count: i64 = 0;
                let mut next = 0usize;
                for j in 0..n {
                    let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                    debug_assert_eq!(s, 0);
                    while next <= e {
                        if !matches!(arg(next, 0), Value::Null) && !excl(j, next) {
                            count += 1;
                        }
                        next += 1;
                    }
                    out[j] = Value::BigInt(count);
                }
            } else if let Some(cat) = sum_int_cat {
                let icat = if cat == NumCat::Small {
                    NumCat::Int
                } else {
                    cat
                };
                let mut acc: i128 = 0;
                let mut any = false;
                let mut next = 0usize;
                for j in 0..n {
                    let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                    debug_assert_eq!(s, 0);
                    while next <= e {
                        let v = arg(next, 0);
                        // v1.31: excluded rows never accumulate (PG19
                        // skips their transition function calls).
                        if !matches!(v, Value::Null) && !excl(j, next) {
                            any = true;
                            acc = acc
                                .checked_add(to_i128(&v))
                                .ok_or_else(|| exec_err("22003", "integer out of range"))?;
                        }
                        next += 1;
                    }
                    out[j] = if any {
                        fit_int_result(icat, acc)?
                    } else {
                        Value::Null
                    };
                }
            } else {
                // v0.92: static array_agg overload probe for the windowed
                // path (schema-free: array ctors and casts to array).
                let array_input = *f == AggFunc::ArrayAgg
                    && spec
                        .args
                        .first()
                        .is_some_and(|a| expr_is_statically_array(a, None));
                for j in 0..n {
                    let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                    // v1.90: windowed SQL/JSON constructor aggregates
                    // need their marker options and (for
                    // JSON_OBJECTAGG) both argument streams, which
                    // the single-stream path below cannot carry.
                    if matches!(f, AggFunc::JsonArrayAgg | AggFunc::JsonObjectAggSql) {
                        let is_obj = *f == AggFunc::JsonObjectAggSql;
                        let marker_expr = if is_obj { &spec.args[1] } else { &spec.args[0] };
                        let (_, o) = super::json::jsonagg_opt_unwrap(marker_expr);
                        let o = o.unwrap_or_default();
                        let kcat = super::json::ctor_cat_shallow_nodb(&spec.args[0]);
                        let vcat = if is_obj {
                            super::json::ctor_cat_shallow_nodb(&spec.args[1])
                        } else {
                            kcat
                        };
                        let mut nrows = 0usize;
                        let mut cargs: Vec<super::json::CtorArg> = Vec::new();
                        let mut cpairs: Vec<(super::json::CtorArg, super::json::CtorArg)> =
                            Vec::new();
                        if s <= e {
                            for p in s..=e {
                                if filt(p) || excl(j, p) {
                                    continue;
                                }
                                nrows += 1;
                                if is_obj {
                                    cpairs.push((
                                        super::json::CtorArg {
                                            v: arg(p, 0),
                                            cat: kcat,
                                            fmt: false,
                                            enc: 0,
                                            cast_to_json: false,
                                        },
                                        super::json::CtorArg {
                                            v: arg(p, 1),
                                            cat: vcat,
                                            fmt: o.fmt,
                                            enc: o.enc,
                                            cast_to_json: false,
                                        },
                                    ));
                                } else {
                                    cargs.push(super::json::CtorArg {
                                        v: arg(p, 0),
                                        cat: vcat,
                                        fmt: o.fmt,
                                        enc: o.enc,
                                        cast_to_json: false,
                                    });
                                }
                            }
                        }
                        out[j] = if nrows == 0 {
                            Value::Null
                        } else if is_obj {
                            let (text, jb) = super::json::ctor_build_object_parts(
                                cpairs,
                                !o.null_on_null,
                                o.unique,
                                &o.spec,
                                true,
                            )?;
                            super::json::ctor_apply_returning_pure(text, &jb, &o.spec)?
                        } else {
                            let (text, jb) = super::json::ctor_build_array_parts(
                                cargs,
                                !o.null_on_null,
                                &o.spec,
                                true,
                            )?;
                            super::json::ctor_apply_returning_pure(text, &jb, &o.spec)?
                        };
                        continue;
                    }
                    let mut vals: Vec<Value> = Vec::new();
                    if s <= e {
                        for p in s..=e {
                            // v1.29: skip FILTERed-out rows (PG19
                            // nodeWindowAgg.c "Skip anything FILTERed
                            // out").
                            if filt(p) {
                                continue;
                            }
                            // v1.31: skip excluded rows (PG19
                            // `row_is_in_frame`).
                            if excl(j, p) {
                                continue;
                            }
                            let v = arg(p, 0);
                            // v0.92: array_agg keeps NULL inputs (PG19:
                            // "Collects all the input values, including
                            // nulls, into an array"); other aggregates
                            // skip nulls, like their grouped
                            // counterparts. (PG19 rejects ORDER BY
                            // inside windowed aggregates with 0A000, so
                            // no sort key applies here.)
                            if *f == AggFunc::ArrayAgg
                                || matches!(f, AggFunc::JsonAgg | AggFunc::JsonbAgg)
                                || !matches!(v, Value::Null)
                            {
                                vals.push(v);
                            }
                        }
                    }
                    out[j] = eval_window_agg(*f, &vals, array_input)?;
                }
            }
        }
        // v2.59: user-defined aggregate as a window function — fold
        // the frame's pre-evaluated argument tuples through the
        // aggregate's transition/final functions per row.
        WindowFunc::User(name) => {
            let def = find_user_agg(&q.eng.db, name)
                .ok_or_else(|| exec_err("42883", format!("function {}() does not exist", name)))?;
            // Bolt: this engine never records MSFUNC/MINVFUNC for a
            // user aggregate (AggDef has no such fields — PG's moving-
            // aggregate clauses are validated and discarded at CREATE
            // AGGREGATE), so a user aggregate's window result already
            // depends only on a forward-only SFUNC replay over the
            // frame's tuples in partition order — never an inverse.
            // When the frame's start is pinned at 0 (the implicit
            // default frame, and the most common real one) and
            // neither FILTER nor frame exclusion is in play (both
            // would make a tuple's inclusion depend on which output
            // row j is currently being computed, not just its
            // position — see the identical `has_exclusion`/`has_filter`
            // gate on the built-in cumulative fast paths above), the
            // frame only ever grows, so a single running `UserAggFold`
            // can be fed just the newly-entered tuples each row
            // instead of re-gathering and re-folding the whole prefix
            // (including a fresh INITCOND parse) from scratch —
            // O(n) rebuild+refold per row, O(n^2) per partition,
            // down to amortized O(1) extra transition calls per row.
            if frame_start_is_unbounded_preceding(spec)
                && spec.filter.is_none()
                && matches!(spec.exclusion, FrameExclusion::NoOthers)
            {
                let mut fold = UserAggFold::new(q, &def)?;
                let mut next = 0usize;
                for j in 0..n {
                    let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                    debug_assert_eq!(s, 0);
                    while next <= e {
                        let vals = input.arg_vals.get(idxs[next]).cloned().unwrap_or_default();
                        fold.step(q, &def, &vals)?;
                        next += 1;
                    }
                    out[j] = fold.finalize(q, &def)?;
                }
            } else {
                for j in 0..n {
                    let (s, e) = resolve_frame(spec, input, idxs, j, &peer_id, &mut range_cursor)?;
                    let mut tuples: Vec<Vec<Value>> = Vec::new();
                    if s <= e {
                        for p in s..=e {
                            if spec.filter.is_some()
                                && !input.filter_vals.get(idxs[p]).copied().unwrap_or(true)
                            {
                                continue;
                            }
                            if !matches!(spec.exclusion, FrameExclusion::NoOthers)
                                && frame_excluded(&spec.exclusion, &peer_id, j, p)
                            {
                                continue;
                            }
                            tuples.push(input.arg_vals.get(idxs[p]).cloned().unwrap_or_default());
                        }
                    }
                    out[j] = eval_user_agg_values(q, name, &tuples, spec.distinct)?;
                }
            }
        }
    }
    Ok(out)
}

/// v0.10: evaluate a windowed aggregate over frame values.
pub(crate) fn eval_window_agg(
    f: AggFunc,
    vals: &[Value],
    array_input: bool,
) -> Result<Value, ExecError> {
    match f {
        AggFunc::Count => {
            // count(x): non-null inputs; count(*): all rows. (NULLs are
            // filtered by the caller for count(x).)
            Ok(Value::BigInt(vals.len() as i64))
        }
        AggFunc::Sum => sum_vals(vals),
        AggFunc::Avg => avg_vals(vals),
        AggFunc::BoolAnd => bool_and_vals(vals),
        AggFunc::BoolOr => bool_or_vals(vals),
        AggFunc::AnyValue => Ok(vals.first().cloned().unwrap_or(Value::Null)),
        // v2.41: windowed regression aggregates need the paired (Y, X)
        // stream, which the window machinery does not carry; PG19
        // supports them, so this is a documented approximation gap
        // (the grouped path is exact).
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
        | AggFunc::CovarSamp => Err(exec_err(
            "0A000",
            "regression aggregates are not supported as window functions",
        )),
        AggFunc::BitAnd | AggFunc::BitOr | AggFunc::BitXor => bit_agg_vals(f, vals),
        AggFunc::VarianceSamp => variance_vals(vals, "variance", true, true),
        AggFunc::VariancePop => variance_vals(vals, "var_pop", false, true),
        AggFunc::StddevSamp => variance_vals(vals, "stddev", true, false),
        AggFunc::StddevPop => variance_vals(vals, "stddev_pop", false, false),
        AggFunc::Min | AggFunc::Max => {
            let mut best: Option<&Value> = None;
            for v in vals {
                match best {
                    None => best = Some(v),
                    Some(b) => {
                        let ord = cmp_ordering(v, b, CmpOp::Lt)?.expect("non-null values compare");
                        let better = if f == AggFunc::Min {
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
        AggFunc::StringAgg => Err(exec_err(
            "0A000",
            "string_agg is not supported as a window function",
        )),
        // v0.92: PG19 supports array_agg as a window function; NULLs
        // are kept for array_agg (see array_agg_final) — the caller
        // only filters them for the other aggregates. The static arg
        // type picks the overload (schema-free probe: array ctors and
        // casts; the windowed path has no query schema handy).
        AggFunc::ArrayAgg => array_agg_final(vals.to_vec(), array_input),
        // v1.84: windowed json_agg/jsonb_agg render the frame values
        // exactly like the grouped finalize (NULLs kept by the
        // caller for these two, as for array_agg).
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
            for v in vals {
                elems.push(datum_to_jsonb(v)?);
            }
            Ok(Value::jsonb(JsonbVal::Array(elems).render()))
        }
        // v2.42: xmlagg as a window aggregate (same final as agg.rs).
        AggFunc::XmlAgg => {
            let mut out = String::new();
            let mut any = false;
            for v in vals {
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
        // v1.90: windowed SQL/JSON constructor aggregates are
        // intercepted in compute_partition (they need their marker
        // options and both argument streams); reaching here means a
        // caller without that interception — fail like the other
        // two-stream aggregates.
        AggFunc::JsonArrayAgg | AggFunc::JsonObjectAggSql => Err(exec_err(
            "0A000",
            "SQL/JSON constructor aggregate is not supported as a window function here",
        )),
        AggFunc::JsonObjectAgg | AggFunc::JsonbObjectAgg => Err(exec_err(
            "0A000",
            "json_object_agg is not supported as a window function",
        )),
        // v1.88: windowed range aggregates share the grouped logic.
        AggFunc::RangeAgg => {
            let mut ranges: Vec<RangeVal> = Vec::new();
            let mut elem_name: Option<(RangeElem, Option<String>)> = None;
            for v in vals {
                match v {
                    Value::Range(r) => {
                        elem_name = Some((r.elem, r.name.clone()));
                        ranges.push((**r).clone());
                    }
                    Value::Multirange(m) => {
                        elem_name = Some((m.elem, m.name.clone()));
                        ranges.extend(m.ranges.iter().cloned());
                    }
                    Value::Null => {}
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
            // v1.91: PG range_agg_finalfn returns NULL on zero
            // non-NULL inputs (see agg.rs).
            if elem_name.is_none() {
                return Ok(Value::Null);
            }
            let (elem, mname) = elem_name.unwrap_or((RangeElem::Int4, None));
            Ok(Value::multirange(super::ranges::normalize_multi(
                elem, mname, ranges,
            )))
        }
        AggFunc::RangeIntersectAgg => {
            let mut acc: Option<MultiVal> = None;
            let mut single = true;
            for v in vals {
                let m = match v {
                    Value::Range(r) => super::ranges::multi_from_range((**r).clone()),
                    Value::Multirange(m) => {
                        single = false;
                        (**m).clone()
                    }
                    Value::Null => continue,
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
            match acc {
                None => Ok(Value::Null),
                Some(acc) if single && acc.ranges.len() == 1 => {
                    Ok(Value::range(acc.ranges[0].clone()))
                }
                Some(acc) if single && acc.ranges.is_empty() => Ok(Value::range(
                    super::ranges::empty_range(acc.elem, acc.name.clone()),
                )),
                Some(acc) => Ok(Value::multirange(acc)),
            }
        }
    }
}

/// A query is aggregated when it has GROUP BY / HAVING, or an aggregate
/// anywhere at its own level (select list, HAVING, or ORDER BY — the
/// Postgres rule).
pub(crate) fn is_agg_query(stmt: &SelectStmt) -> bool {
    !stmt.group_by.is_empty()
        || stmt.having.is_some()
        || stmt.items.iter().any(|i| match i {
            SelectItem::Expr { expr, .. } => contains_agg(expr),
            _ => false,
        })
        || stmt.order_by.iter().any(|o| contains_agg(&o.expr))
        // v0.52: an aggregate inside DISTINCT ON (e.g. `DISTINCT ON
        // (count(*))`) makes the whole query aggregated — PG19 treats the
        // key as a group-level expression.
        || stmt.distinct_on.iter().any(|e| contains_agg(e))
}
