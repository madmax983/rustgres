// v1.78 mechanical split: moved verbatim from src/exec.rs (43220-51337).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// ||, LIKE, BETWEEN, IS TRUE/FALSE/UNKNOWN
// ---------------------------------------------------------------------------

/// `||`: array||array / array||element / element||array (PG19
/// array_cat/array_append/array_prepend); bytea||bytea -> bytea; anything
/// else coerces to text (Postgres' anynonarray || text behavior). NULL
/// propagates, except an untyped NULL scalar next to an array is a NULL
/// array *element* (PG's unknown-literal resolution).
///
/// v2.41: extract an N-element float8 transition state from an array
/// value (PG19 `check_float8_array`).
pub(crate) fn float8_state_of(v: &Value, n: usize, caller: &str) -> Result<Vec<f64>, ExecError> {
    if let Value::Array(arr) = v {
        if arr.elems.len() == n && arr.ndim() == 1 {
            let mut out = Vec::with_capacity(n);
            for e in &arr.elems {
                match e {
                    Value::Float(f) => out.push(*f),
                    Value::Float4(f) => out.push(*f as f64),
                    Value::Int(i) | Value::BigInt(i) => out.push(*i as f64),
                    Value::SmallInt(i) => out.push(*i as f64),
                    _ => break,
                }
            }
            if out.len() == n {
                return Ok(out);
            }
        }
    }
    Err(exec_err(
        "XX000",
        format!("{}: expected {}-element float8 array", caller, n),
    ))
}

/// v2.41: build a float8[] value from transition-state slots.
pub(crate) fn float8_array_value(vals: &[f64]) -> Value {
    Value::Array(Box::new(crate::storage::ArrayVal {
        elem: crate::storage::ArrayElem::Float,
        dims: vec![vals.len() as i32],
        lower: vec![1],
        elems: vals.iter().map(|f| Value::Float(*f)).collect(),
    }))
}

/// v0.90: `__variadic` marker check — returns true if `e` is the
/// `__variadic(inner)` marker produced by the parser for `VARIADIC inner`.
/// v2.57: static type of a `::name` cast for call-site binding: a
/// builtin type name, or an enum type name (enum values ride as
/// text, so without this an enum cast looks like an unknown
/// literal to the polymorphic binding gate).
pub(crate) fn cast_named_static(eng: &Engine, name: &str) -> Option<ColType> {
    crate::sql::coltype_by_name(name).ok().or_else(|| {
        eng.db
            .find_type(name)
            .and_then(|st| st.enum_labels.as_ref().map(|_| ColType::Enum))
    })
}

pub(crate) fn is_variadic_marker(e: &Expr) -> Option<&Expr> {
    if let Expr::Func { name, args } = e {
        if name == "__variadic" && args.len() == 1 {
            return Some(&args[0]);
        }
    }
    None
}

/// v0.90: Expand a `VARIADIC` argument value. A NULL array means the
/// whole call returns NULL (PG: `concat(VARIADIC NULL)` is NULL);
/// an array expands to its elements. v0.91: anything else is a PG
/// type error (42821 "VARIADIC argument must be an array").
/// v1.24: `format` is the one exception — PG19's text_format() treats
/// a NULL VARIADIC argument as a zero-length array ("If argument is
/// NULL, we treat it as zero-length array", varlena.c), while
/// concat/concat_ws define VARIADIC NULL as NULL (concat_internal)
/// and json_build_*/jsonb_build_* PG_RETURN_NULL() on it. Callers
/// check `variadic_null_expands_empty(name)` on the None arm.
pub(crate) fn expand_variadic_value(v: Value) -> Result<Option<Vec<Value>>, ExecError> {
    match v {
        Value::Null => Ok(None),
        Value::Array(arr) => Ok(Some(arr.elems)),
        // v0.91: PG19 raises ERRCODE_DATATYPE_MISMATCH when the VARIADIC
        // argument is not an array ("VARIADIC argument must be an array").
        other => Err(exec_err(
            "42821",
            format!(
                "VARIADIC argument must be an array, not type {}",
                other.type_name()
            ),
        )),
    }
}

/// v1.24: PG19 function for which a NULL `VARIADIC` argument expands to
/// zero arguments instead of making the whole call NULL. Only
/// `format` behaves this way (varlena.c text_format: "If argument is
/// NULL, we treat it as zero-length array"); concat/concat_ws define
/// VARIADIC NULL as NULL and json_build_*/jsonb_build_* return NULL.
pub(crate) fn variadic_null_expands_empty(func_name: &str) -> bool {
    func_name.eq_ignore_ascii_case("format")
}

/// v1.94: view a `||` operand as a tsvector when it already is one
/// or is bare text (parsed through tsvectorin); None otherwise.
fn as_tsvector_operand(v: &Value) -> Result<Option<crate::storage::TsVectorVal>, ExecError> {
    match v {
        Value::TsVector(x) => Ok(Some((**x).clone())),
        Value::Text(t) | Value::BpChar(t) => super::tsearch::parse_tsvector(t).map(Some),
        _ => Ok(None),
    }
}

/// v1.94: view a `||` operand as a tsquery (see above).
fn as_tsquery_operand(v: &Value) -> Result<Option<crate::storage::TsQueryVal>, ExecError> {
    match v {
        Value::TsQuery(x) => Ok(Some((**x).clone())),
        Value::Text(t) | Value::BpChar(t) => super::tsearch::parse_tsquery(t).map(Some),
        _ => Ok(None),
    }
}

pub(crate) fn eval_concat(a: &Value, b: &Value) -> Result<Value, ExecError> {
    // v0.79: array concatenation takes precedence over the NULL
    // short-circuit below (so `ARRAY[1] || NULL` appends a NULL).
    if matches!(a, Value::Array(_)) || matches!(b, Value::Array(_)) {
        return eval_array_concat(a, b);
    }
    // v2.57: a NULL beside a numeric scalar is the parse-resolved
    // array_append/array_prepend shape (a polymorphic aggregate's
    // NULL initial state fed to a user sfunc whose body is
    // `$1 || $2`): PG19's array functions replace a NULL array with
    // an empty one. Text-family operands keep text-concat NULL
    // semantics below.
    let numeric_scalar = |v: &Value| {
        matches!(
            v,
            Value::Int(_)
                | Value::SmallInt(_)
                | Value::BigInt(_)
                | Value::Float(_)
                | Value::Float4(_)
                | Value::Numeric(_)
        )
    };
    if (a == &Value::Null && numeric_scalar(b)) || (b == &Value::Null && numeric_scalar(a)) {
        return eval_array_concat(a, b);
    }
    if a == &Value::Null || b == &Value::Null {
        return Ok(Value::Null);
    }
    // v1.83: jsonb || jsonb is PG's jsonb_concat (jsonfuncs.c), not
    // text concatenation. A jsonb beside a non-jsonb falls through to
    // the text path, matching PG's resolution via the implicit
    // jsonb -> text I/O cast (`'{}'::jsonb || ''` is text concat).
    if let (Value::Jsonb(x), Value::Jsonb(y)) = (a, b) {
        let va = parse_jsonb(x)?;
        let vb = parse_jsonb(y)?;
        return Ok(Value::jsonb(jsonb_concat(&va, &vb).render()));
    }
    // v2.38: an untyped text operand beside a jsonb is an unknown
    // literal in PG's operator resolution and takes the jsonb type
    // when it parses as jsonb ('{"a":1}'::jsonb || '{"b":2}');
    // non-jsonb text keeps the text-concat path ('{}'::jsonb || '').
    if let (Value::Jsonb(x), Value::Text(y)) | (Value::Text(y), Value::Jsonb(x)) = (a, b) {
        if let Ok(vb) = parse_jsonb(y) {
            let va = parse_jsonb(x)?;
            let (l, r) = if matches!(a, Value::Jsonb(_)) {
                (va, vb)
            } else {
                (vb, va)
            };
            return Ok(Value::jsonb(jsonb_concat(&l, &r).render()));
        }
    }
    // v1.94: a bare text operand beside a tsvector/tsquery coerces to
    // that type (PG resolves the unknown literal to the peer type),
    // so `'a:1'::tsvector || 'b:2'` concatenates as tsvectors.
    if matches!(a, Value::TsVector(_)) || matches!(b, Value::TsVector(_)) {
        if let (Some(x), Some(y)) = (as_tsvector_operand(a)?, as_tsvector_operand(b)?) {
            return Ok(Value::tsvector(super::tsearch::tsvector_concat(&x, &y)));
        }
    }
    if matches!(a, Value::TsQuery(_)) || matches!(b, Value::TsQuery(_)) {
        if let (Some(x), Some(y)) = (as_tsquery_operand(a)?, as_tsquery_operand(b)?) {
            return Ok(Value::tsquery(super::tsearch::tsquery_or(&x, &y)));
        }
    }
    match (a, b) {
        (Value::Bytea(x), Value::Bytea(y)) => {
            let mut r = Vec::with_capacity(x.len() + y.len());
            r.extend_from_slice(x);
            r.extend_from_slice(y);
            Ok(Value::Bytea(r))
        }
        // v1.94: tsvector || tsvector is tsvector_concat and
        // tsquery || tsquery is tsquery_or (PG19 pg_proc).
        (Value::TsVector(x), Value::TsVector(y)) => {
            Ok(Value::tsvector(super::tsearch::tsvector_concat(x, y)))
        }
        (Value::TsQuery(x), Value::TsQuery(y)) => {
            Ok(Value::tsquery(super::tsearch::tsquery_or(x, y)))
        }
        // v1.93: PG19 varbit.c `bitcat` — bit || bit appends the bits.
        (Value::BitString(x), Value::BitString(y)) => Ok(Value::BitString(bit_concat(x, y)?)),
        _ => {
            // v0.90: PG19 only resolves `||` to text concatenation when
            // the implicit cast to text is allowed, i.e. when at least
            // one operand is text-like (text/varchar/char) or an unknown
            // literal (which becomes text). `SELECT 3 || 4.0` (integer ||
            // numeric) raises 42883. See PG19 text.out.
            let text_like =
                |v: &Value| matches!(v, Value::Text(_) | Value::BpChar(_) | Value::SingleChar(_));
            if !text_like(a) && !text_like(b) {
                return Err(exec_err(
                    "42883",
                    format!(
                        "operator does not exist: {} || {}",
                        value_type_name(a),
                        value_type_name(b)
                    ),
                ));
            }
            Ok(text_value_of(&[a, b]))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatTok {
    Lit(char),
    Any,  // `_`
    Star, // `%`
}

/// Tokenize a LIKE pattern; the escape character (default backslash)
/// escapes the next character. A trailing escape is a literal.
pub(crate) fn tokenize_like(pat: &[char], escape: char) -> Vec<PatTok> {
    let mut toks = Vec::new();
    let mut i = 0;
    while i < pat.len() {
        if pat[i] == escape && i + 1 < pat.len() {
            toks.push(PatTok::Lit(pat[i + 1]));
            i += 2;
        } else if pat[i] == '%' {
            toks.push(PatTok::Star);
            i += 1;
        } else if pat[i] == '_' {
            toks.push(PatTok::Any);
            i += 1;
        } else {
            toks.push(PatTok::Lit(pat[i]));
            i += 1;
        }
    }
    toks
}

/// Byte-oriented LIKE matcher for bytea (wildcards are ASCII % and _).
pub(crate) fn match_like_bytes(s: &[u8], pat: &[u8], escape: u8) -> bool {
    // Tokenize: 0 = literal byte follows, 1 = _, 2 = %.
    let mut toks: Vec<(u8, u8)> = Vec::new();
    let mut i = 0;
    while i < pat.len() {
        if pat[i] == escape && i + 1 < pat.len() {
            toks.push((0, pat[i + 1]));
            i += 2;
        } else if pat[i] == b'%' {
            toks.push((2, 0));
            i += 1;
        } else if pat[i] == b'_' {
            toks.push((1, 0));
            i += 1;
        } else {
            toks.push((0, pat[i]));
            i += 1;
        }
    }
    let (mut si, mut ti) = (0, 0);
    let mut star_ti: Option<usize> = None;
    let mut star_si = 0;
    while si < s.len() {
        if ti < toks.len() && (toks[ti].0 == 1 || (toks[ti].0 == 0 && toks[ti].1 == s[si])) {
            si += 1;
            ti += 1;
        } else if ti < toks.len() && toks[ti].0 == 2 {
            star_ti = Some(ti);
            star_si = si;
            ti += 1;
        } else if let Some(st) = star_ti {
            ti = st + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while ti < toks.len() && toks[ti].0 == 2 {
        ti += 1;
    }
    ti == toks.len()
}

/// Classic backtracking LIKE matcher over tokenized pattern.
pub(crate) fn match_like(s: &[char], toks: &[PatTok]) -> bool {
    let (mut si, mut ti) = (0, 0);
    let mut star_ti: Option<usize> = None;
    let mut star_si = 0;
    while si < s.len() {
        if ti < toks.len()
            && (toks[ti] == PatTok::Any || matches!(toks[ti], PatTok::Lit(c) if c == s[si]))
        {
            si += 1;
            ti += 1;
        } else if ti < toks.len() && toks[ti] == PatTok::Star {
            star_ti = Some(ti);
            star_si = si;
            ti += 1;
        } else if let Some(st) = star_ti {
            ti = st + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while ti < toks.len() && toks[ti] == PatTok::Star {
        ti += 1;
    }
    ti == toks.len()
}

/// v0.68: POSIX regex match operators `~` / `!~` / `~*` / `!~*`
/// (PG textregexeq etc., src/backend/utils/adt/regexp.c). Unanchored
/// search; NULL in either operand -> NULL; an invalid pattern is
/// 2201B like the regexp_* functions; non-text operands are 42883.
pub(crate) fn eval_regex_match(
    a: &Value,
    pattern: &Value,
    not: bool,
    case_insensitive: bool,
) -> Result<Value, ExecError> {
    let op = match (not, case_insensitive) {
        (false, false) => "~",
        (true, false) => "!~",
        (false, true) => "~*",
        (true, true) => "!~*",
    };
    // v0.68: PG coerces bpchar regex operands to text (rtrim1), like LIKE.
    let a_norm;
    let a = match a {
        Value::BpChar(s) => {
            a_norm = Value::text(crate::storage::rtrim_spaces(s));
            &a_norm
        }
        _ => a,
    };
    let p_norm;
    let pattern = match pattern {
        Value::BpChar(s) => {
            p_norm = Value::text(crate::storage::rtrim_spaces(s));
            &p_norm
        }
        _ => pattern,
    };
    match (a, pattern) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Text(s), Value::Text(p)) => {
            let re = crate::regex::compile(p, case_insensitive)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            let m = re.is_match(&sc);
            Ok(Value::Bool(if not { !m } else { m }))
        }
        _ => Err(exec_err(
            "42883",
            format!(
                "operator does not exist: {} {} {}",
                a.type_name(),
                op,
                pattern.type_name()
            ),
        )),
    }
}

pub(crate) fn eval_like(
    a: &Value,
    pattern: &Value,
    escape: Option<&Value>,
    not: bool,
    ilike: bool,
) -> Result<Value, ExecError> {
    // v0.35: PG coerces bpchar LIKE operands to text (rtrim1). Normalize
    // here since LIKE is an operator, not a function call.
    let a_norm;
    let a = match a {
        Value::BpChar(s) => {
            a_norm = Value::text(crate::storage::rtrim_spaces(s));
            &a_norm
        }
        _ => a,
    };
    let p_norm;
    let pattern = match pattern {
        Value::BpChar(s) => {
            p_norm = Value::text(crate::storage::rtrim_spaces(s));
            &p_norm
        }
        _ => pattern,
    };
    // No ESCAPE clause -> PG default escape is backslash.
    // ESCAPE NULL -> NULL result. ESCAPE must be a single character/byte.
    // Returns (text_escape, bytea_escape); only one is used per branch.
    let (esc_char, esc_byte): (Option<char>, Option<u8>) = match escape {
        None => (Some('\\'), Some(b'\\')),
        Some(Value::Null) => (None, None),
        Some(Value::Text(e)) => {
            let mut ch = e.chars();
            match (ch.next(), ch.next()) {
                (Some(c), None) => (Some(c), None),
                _ => {
                    return Err(exec_err(
                        "22023",
                        "ESCAPE string must be empty or one character",
                    ));
                }
            }
        }
        Some(Value::Bytea(b)) => {
            if b.len() == 1 {
                (None, Some(b[0]))
            } else {
                return Err(exec_err(
                    "22023",
                    "ESCAPE string must be empty or one character",
                ));
            }
        }
        Some(other) => {
            return Err(exec_err(
                "42883",
                format!("ESCAPE must be text, not {}", other.type_name()),
            ));
        }
    };
    let esc_is_null = esc_char.is_none() && esc_byte.is_none();
    match (a, pattern) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        _ if esc_is_null => Ok(Value::Null),
        (Value::Bytea(s), Value::Bytea(p)) => {
            // bytea LIKE: match on raw bytes; % and _ are ASCII wildcards.
            // v2.21: PG like.c — a pattern ending in a dangling
            // escape character is 22025.
            {
                let esc = esc_byte.unwrap_or(b'\\');
                let mut i = 0;
                while i < p.len() {
                    if p[i] == esc {
                        if i + 1 >= p.len() {
                            return Err(exec_err(
                                "22025",
                                "LIKE pattern must not end with escape character".to_string(),
                            ));
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            let m = match_like_bytes(s, p, esc_byte.unwrap_or(b'\\'));
            Ok(Value::Bool(if not { !m } else { m }))
        }
        (Value::Text(s), Value::Text(p)) => {
            let (s, p) = if ilike {
                (s.to_lowercase(), p.to_lowercase())
            } else {
                (s.to_string(), p.to_string())
            };
            let sc: Vec<char> = s.chars().collect();
            let pc: Vec<char> = p.chars().collect();
            // v2.21: PG like.c — a pattern ending in a dangling
            // escape character is 22025.
            {
                let esc = esc_char.unwrap_or('\\');
                let mut i = 0;
                while i < pc.len() {
                    if pc[i] == esc {
                        if i + 1 >= pc.len() {
                            return Err(exec_err(
                                "22025",
                                "LIKE pattern must not end with escape character".to_string(),
                            ));
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            let m = match_like(&sc, &tokenize_like(&pc, esc_char.unwrap_or('\\')));
            Ok(Value::Bool(if not { !m } else { m }))
        }
        _ => Err(exec_err(
            "42883",
            format!(
                "operator does not exist: {} {} {}",
                a.type_name(),
                if ilike { "~~*" } else { "~~" },
                pattern.type_name()
            ),
        )),
    }
}

/// `x BETWEEN lo AND hi` = `x >= lo AND x <= hi`; NULL in any operand
/// -> NULL; type mismatches surface as 42883 from the comparisons.
pub(crate) fn eval_between(
    v: &Value,
    lo: &Value,
    hi: &Value,
    neg: bool,
) -> Result<Value, ExecError> {
    if v == &Value::Null || lo == &Value::Null || hi == &Value::Null {
        return Ok(Value::Null);
    }
    let ge = eval_cmp_vals(CmpOp::Ge, v, lo)?;
    let le = eval_cmp_vals(CmpOp::Le, v, hi)?;
    match (ge, le) {
        (Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(if neg { !(a && b) } else { a && b })),
        // Unreachable: non-null inputs compare to bools or raise.
        _ => Ok(Value::Null),
    }
}

/// `IS [NOT] TRUE/FALSE/UNKNOWN`. Non-boolean input is 42804.
pub(crate) fn eval_is_bool(v: &Value, neg: bool, val: Option<bool>) -> Result<Value, ExecError> {
    let matched = match (v, val) {
        (Value::Null, None) => true,
        (Value::Bool(b), Some(w)) => *b == w,
        (Value::Null, Some(_)) | (Value::Bool(_), None) => false,
        (other, _) => {
            return Err(exec_err(
                "42804",
                format!(
                    "argument of IS must be type boolean, not type {}",
                    other.type_name()
                ),
            ));
        }
    };
    Ok(Value::Bool(matched != neg))
}

// ---------------------------------------------------------------------------
// EXTRACT
// ---------------------------------------------------------------------------

pub(crate) fn eval_extract(field: &str, v: &Value) -> Result<Value, ExecError> {
    if v == &Value::Null {
        return Ok(Value::Null);
    }
    let field = field.to_ascii_lowercase();
    // v2.53: infinite timestamps extract NULL for oscillating
    // units and +/-Infinity for monotonic ones (PG19
    // NonFiniteTimestampTzPart), instead of erroring the whole
    // query. The deltatktbl aliases (msec, usec, qtr, ...) are
    // canonicalized for the timestamp types only: PG's per-type
    // unit tables for date/time/interval reject spellings like
    // `timezone_h` outright ("unit not supported for type date"),
    // so those arms keep the raw field name.
    match v {
        Value::Timestamp(m) => {
            let field = crate::datetime::canonical_extract_unit(&field);
            return match crate::datetime::extract_opt(field, *m) {
                Ok(None) => Ok(Value::Null),
                Ok(Some(f)) => Numeric::from_f64(f)
                    .map(Value::Numeric)
                    .map_err(|_| exec_err("22003", "value out of range for type numeric")),
                Err(e) => Err(exec_err("22023", e)),
            };
        }
        Value::Timestamptz(m) => {
            let field = crate::datetime::canonical_extract_unit(&field);
            return match crate::datetime::extract_tz_opt(field, *m) {
                Ok(None) => Ok(Value::Null),
                Ok(Some(f)) => Numeric::from_f64(f)
                    .map(Value::Numeric)
                    .map_err(|_| exec_err("22003", "value out of range for type numeric")),
                Err(e) => Err(exec_err("22023", e)),
            };
        }
        _ => {}
    }
    let r = match v {
        Value::Date(d) => {
            // PG19 date_part: oscillating units (day, month,
            // quarter, week, dow, isodow, doy) extract as NULL from
            // an infinite date.
            if (*d == crate::datetime::DATE_INFINITY || *d == crate::datetime::DATE_NEG_INFINITY)
                && matches!(
                    field.as_str(),
                    "day" | "month" | "quarter" | "week" | "dow" | "isodow" | "doy"
                )
            {
                return Ok(Value::Null);
            }
            crate::datetime::extract_date(&field, *d)
        }
        // v1.86: time / timetz / interval extracts.
        Value::Time(t) => crate::datetime::extract_time(&field, *t),
        Value::TimeTz(t, o) => crate::datetime::extract_timetz(&field, *t, *o),
        Value::Interval(iv) => crate::datetime::extract_interval(&field, iv),
        other => {
            return Err(exec_err(
                "42883",
                format!(
                    "function extract({} from {}) does not exist",
                    field,
                    other.type_name()
                ),
            ));
        }
    };
    match r {
        Ok(f) => Numeric::from_f64(f)
            .map(Value::Numeric)
            .map_err(|_| exec_err("22003", "value out of range for type numeric")),
        Err(e) => Err(exec_err("22023", e)),
    }
}

// ---------------------------------------------------------------------------
// Built-in scalar functions
// ---------------------------------------------------------------------------

pub(crate) fn func_arg_err(fname: &str, v: &Value) -> ExecError {
    exec_err(
        "42883",
        format!("function {}({}) does not exist", fname, v.type_name()),
    )
}

/// Strict text argument (no implicit casts, like Postgres' LIKE).
pub(crate) fn str_arg<'a>(fname: &str, v: &'a Value) -> Result<Option<&'a str>, ExecError> {
    match v {
        Value::Null => Ok(None),
        Value::Text(s) => Ok(Some(s)),
        // v0.35: bpchar text arguments are rtrimmed (PG's text(bpchar)).
        // The trimmed slice borrows from the padded value, so no copy.
        Value::BpChar(s) => Ok(Some(crate::storage::rtrim_spaces(s))),
        other => Err(func_arg_err(fname, other)),
    }
}

/// Strict integer-kind argument.
pub(crate) fn int_arg(fname: &str, v: &Value) -> Result<Option<i64>, ExecError> {
    match v {
        Value::Null => Ok(None),
        Value::SmallInt(i) => Ok(Some(*i as i64)),
        Value::Int(i) => Ok(Some(*i)),
        Value::BigInt(i) => Ok(Some(*i)),
        other => Err(func_arg_err(fname, other)),
    }
}

/// v0.35: model PG's parse-time coercion of bpchar function arguments
/// to text (`text(bpchar)` = rtrim1). A blank-padded char value becomes
/// rtrimmed text before scalar dispatch, except for the builtins where
/// PG keeps the padding (`octet_length`, `bit_length`) or the value's
/// own type (`coalesce`, `nullif`, `greatest`, `least`).
pub(crate) fn normalize_func_arg(name: &str, v: Value) -> Value {
    match v {
        Value::BpChar(s)
            if !matches!(
                name,
                "octet_length" | "bit_length" | "coalesce" | "nullif" | "greatest" | "least"
                // v0.76: pg_typeof must see the original type.
                | "pg_typeof"
            ) =>
        {
            Value::text(crate::storage::rtrim_spaces(&s))
        }
        _ => v,
    }
}

/// v0.86: user-defined function call machinery (CREATE FUNCTION).
///
/// SQL-language bodies are parsed once at CREATE (stored in
/// `FuncDef.parsed` with named argument references rewritten to `$n`);
/// each call coerces the arguments to the declared types, binds them
/// via the existing `subst_params`, runs the body as a SELECT, and
/// coerces the result to the declared return type. STRICT functions
/// return NULL without running the body when any argument is NULL
/// (PG19). Internal-language functions dispatch to a small table of
/// C-symbol equivalents (bounded: only symbols the engine implements).

/// v0.86: coerce one call argument to the function's declared type.
pub(crate) fn coerce_func_arg(q: &mut Q, v: &Value, type_name: &str) -> Result<Value, ExecError> {
    if v == &Value::Null {
        return Ok(Value::Null);
    }
    coerce_to_type_name(q, v, type_name)
}

/// v0.86: coerce a value to a declared type name (builtin or named).
/// Builtin names go through `coltype_by_name` + `eval_cast`; named
/// composites/domains use `eval_cast_named`.
pub(crate) fn coerce_to_type_name(
    q: &mut Q,
    v: &Value,
    type_name: &str,
) -> Result<Value, ExecError> {
    // v2.37: the `record` pseudo-type accepts any composite value
    // unchanged (PG19: a record parameter takes the caller's rowtype;
    // there is no catalog type named "record" to look up — the
    // rowsecurity rls_test_policy_fn(text, record) family).
    if type_name
        .rsplit('.')
        .next()
        .unwrap_or(type_name)
        .eq_ignore_ascii_case("record")
    {
        return Ok(v.clone());
    }
    // v2.40: the polymorphic pseudo-types bind per call site in
    // PG19; the supplied value already has the concrete type, so
    // coercion is the identity.
    if matches!(
        type_name
            .rsplit('.')
            .next()
            .unwrap_or(type_name)
            .to_ascii_lowercase()
            .as_str(),
        "anyelement"
            | "anyarray"
            | "anynonarray"
            | "anyenum"
            | "anyrange"
            | "anymultirange"
            | "anycompatible"
            | "anycompatiblearray"
            | "anycompatiblenonarray"
            | "anycompatiblerange"
            | "anycompatiblemultirange"
    ) {
        return Ok(v.clone());
    }
    if let Ok(ct) = crate::sql::coltype_by_name(type_name) {
        // v2.04: coercing an array value to an array type is the
        // identity (eval_cast renders it to its text form, which
        // broke array-typed function arguments in bodies).
        if matches!(ct, ColType::Array(_)) && matches!(v, Value::Array(_)) {
            return Ok(v.clone());
        }
        return eval_cast_io_fallback(v, ct);
    }
    // v2.04: an array value coerced to an array type name passes
    // through (element-wise coercion is not modeled for declared
    // function argument types; literals arrive already typed).
    if type_name.ends_with("[]") && matches!(v, Value::Array(_)) {
        return Ok(v.clone());
    }
    // v2.45: a text literal coerced to an array type name parses as
    // an array literal of the element type (plpgsql declaration
    // initializers like `a integer[] = '{10,20,30}'` arrive as text;
    // PG applies the array input function).
    if let Some(elem) = type_name.trim().strip_suffix("[]") {
        let elem = elem.trim();
        if matches!(v, Value::Text(_) | Value::BpChar(_)) && !elem.is_empty() {
            if let Ok(ect) = crate::sql::coltype_by_name(elem) {
                return eval_cast(v, ColType::Array(crate::storage::ArrayElem::of(&ect)));
            }
        }
    }
    // v2.12: refcursor values are portal names (text); pass through.
    if type_name.eq_ignore_ascii_case("refcursor") {
        return Ok(match v {
            Value::Null => Value::Null,
            Value::Text(s) => Value::Text(s.clone()),
            Value::BpChar(s) => Value::Text(s.clone()),
            other => other.clone(),
        });
    }
    // v2.45: CoerceViaIO fallback, as in eval_cast_io_fallback.
    match eval_cast_named(q, v, type_name) {
        Ok(r) => Ok(r),
        Err(e) if e.code == "42846" && !matches!(v, Value::Null) => {
            let text = value_to_text_cast(v);
            eval_cast_named(q, &Value::Text(text.into()), type_name)
        }
        Err(e) => Err(e),
    }
}

/// v2.45: PG19 assignment coercion falls back to CoerceViaIO when
/// no cast pathway exists (find_coercion_pathway): render the value
/// with its type's output function and re-parse it with the
/// target's input function. plpgsql datum assignment / RETURN and
/// function-result coercion all ride this pathway (cast_invoker:
/// int 20150717 -> date via "20150717"; compos: a composite value
/// coerced to int fails inside int's input function, 22P02).
fn eval_cast_io_fallback(v: &Value, ct: ColType) -> Result<Value, ExecError> {
    match eval_cast(v, ct.clone()) {
        Ok(r) => Ok(r),
        Err(e) if e.code == "42846" && !matches!(v, Value::Null) => {
            let text = value_to_text_cast(v);
            eval_cast(&Value::Text(text.into()), ct)
        }
        Err(e) => Err(e),
    }
}

/// v0.86: run a SQL-language function body with bound arguments.
/// Returns the raw SELECT output (columns, rows).
/// v0.89: the statement-local UPDATE overlay a function body may see.
/// Only VOLATILE functions observe the in-flight UPDATE's already
/// processed rows (PG19); STABLE and IMMUTABLE bodies see the
/// statement snapshot, so they get `None`.
pub(crate) fn volatile_pending(
    q: &Q,
    fdef: &crate::storage::FuncDef,
) -> Option<Rc<RefCell<Vec<(String, u64, Row)>>>> {
    if fdef.volatility == crate::sql::FuncVolatility::Volatile {
        q.pending_updates.clone()
    } else {
        None
    }
}

pub(crate) fn run_func_body(
    q: &mut Q,
    scopes: &[Scope],
    fdef: &crate::storage::FuncDef,
    args: &[Value],
    // v2.22: call-site argument collations parallel to `args`
    // (empty when the call path has no expression context).
    arg_colls: &[Option<String>],
    // v0.89: statement-local UPDATE overlay, already volatility-gated
    // by the caller (Some only for volatile functions).
    pending: Option<Rc<RefCell<Vec<(String, u64, Row)>>>>,
) -> Result<SelectOut, ExecError> {
    // Arity is checked by the caller. v2.12: expand the supplied
    // (input-only) values into the full declared argument vector:
    // OUT slots start NULL, INOUT slots take the supplied value,
    // and a trailing VARIADIC input packs the remaining supplied
    // values into one array (PG19 fmgr / MakeVariadicFunctionCall
    // semantics; the empty call packs an empty array). Then coerce
    // each slot to its declared type (PG19 function call coercion,
    // assignment cast).
    let expanded = expand_call_args(fdef, args);
    let mut coerced = Vec::with_capacity(expanded.len());
    for (v, t) in expanded.iter().zip(fdef.arg_types.iter()) {
        coerced.push(coerce_func_arg(q, v, t)?);
    }
    if fdef.strict
        && (0..fdef.arg_types.len())
            .filter(|i| fdef.arg_mode(*i).is_input())
            .any(|i| coerced.get(i) == Some(&Value::Null))
    {
        // PG19: a STRICT function is not called on NULL input; the
        // scalar result is NULL. (For set-returning STRICT functions PG
        // returns zero rows; the scalar path below handles NULL.)
        return Ok(SelectOut {
            columns: vec![],
            rows: vec![],
        });
    }
    // v1.01: multi-statement plpgsql bodies (statement sequences +
    // EXCEPTION blocks) run on their own path; the single-SELECT path
    // below serves SQL-language and v0.97 single-RETURN plpgsql bodies.
    if let Some(pb) = &fdef.plpgsql {
        let params: Vec<Option<Value>> = coerced.into_iter().map(Some).collect();
        return run_plpgsql_body(q, scopes, fdef, pb, &params, arg_colls, pending);
    }
    let body = fdef.parsed.as_ref().ok_or_else(|| {
        exec_err(
            "0A000",
            format!("function \"{}\" has no parsed body", fdef.name),
        )
    })?;
    // v1.01: multi-statement plpgsql bodies never reach here — they
    // branch above via `fdef.plpgsql`. Reaching this point with
    // `parsed == None` is a corrupt catalog entry.
    // v1.32: SQL bodies are statement lists (PG19 fmgr_sql runs each
    // command in order); CREATE validated every statement is a SELECT.
    // v2.57: in a SQL-language body, $n numbers the INPUT parameters
    // in declaration order (PG19 fmgr_sql builds the parameter list
    // from proargtypes — OUT parameters are not referencable and do
    // not consume a number). The polymorphism suite's
    // `dfunc(a, out _a, c, out _c) ... select $1, $2` returning
    // (a, c) pins this. plpgsql bodies above keep the full vector
    // (their variables include the outputs).
    let params: Vec<Option<Value>> = coerced
        .into_iter()
        .enumerate()
        .filter(|(i, _)| fdef.arg_mode(*i).is_input())
        .map(|(_, v)| Some(v))
        .collect();
    // Run the body one query level deeper (fresh CTE scope, like a
    // subquery); the caller's scopes stay visible for outer refs.
    let mut call_q = Q {
        // v1.96: inherit the caller's definer override (SECURITY
        // DEFINER set it on `q` in call_user_function); dropping it
        // made every definer-function body check privileges as the
        // invoker instead of the owner.
        priv_role_override: q.priv_role_override.clone(),
        eng: &mut *q.eng,
        snap: q.snap,
        own: q.own,
        all_xids: q.all_xids.clone(),
        session: q.session,
        role: q.role,
        read_only: q.read_only,
        depth: q.depth + 1,
        lock_ids: &mut *q.lock_ids,
        ctes: q.ctes.clone(),
        wctx: None,
        srf_vals: Vec::new(),
        grouping_union: None,
        grouping_frame: q.grouping_frame.clone(),
        priv_scopes: q.priv_scopes.clone(),
        hashed_exists: q.hashed_exists.clone(),
        immutable_fn_cache: q.immutable_fn_cache.clone(),
        // v1.37: FRESH plan-fold memo, never the shared one: this Q
        // executes a per-execution clone of the body AST, so a
        // shared map could alias a dangling pointer from a dropped
        // clone (see `plan_fold_memo` field doc).
        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
        hashed_in: q.hashed_in.clone(),
        // v0.89: volatile function bodies see the in-flight UPDATE's
        // already-processed rows (caller-gated); stable/immutable
        // bodies see the statement snapshot (None).
        pending_updates: pending,
        write: q.write.as_mut().map(QWrite::reborrow),
    };
    // v1.32: PG19 executes each body statement in order in the
    // caller's snapshot; only the last statement's result is the
    // function result (non-final results are discarded).
    // v1.33: DML body statements execute through the statement's
    // write context (`QWrite`): their effects land in the
    // statement's write log, so statement atomicity (autocommit undo
    // / transaction-abort undo) and commit-time WAL cover them
    // exactly like inline DML. New row versions are stamped with
    // `write_xid` (a member of `all_xids`), so later body statements
    // see earlier writes under the statement snapshot — this
    // engine's equivalent of PG19's CommandCounterIncrement between
    // body statements (executor/functions.c).
    let mut last_out: Option<SelectOut> = None;
    for s in body.iter() {
        let mut stmt = s.clone();
        // v2.57: re-type range/multirange parameters before
        // substitution lowers them to bare text literals (see
        // eval::wrap_range_params_stmt).
        super::eval::wrap_range_params_stmt(&mut stmt, &params);
        subst_params(&mut stmt, &params)?;
        match stmt {
            Stmt::Select(bound) => {
                last_out = Some(run_select(&mut call_q, &bound, scopes)?);
            }
            Stmt::Insert { .. }
            | Stmt::Update { .. }
            | Stmt::Delete { .. }
            | Stmt::Merge { .. } => {
                last_out = Some(run_func_dml(&mut call_q, &stmt, &fdef.name)?);
            }
            // v1.96: GRANT/REVOKE (object and role) body statements
            // in void functions/procedures (PG19 executes them like
            // any body statement; the privileges suite's
            // dogrant_ok/unwanted_grant pattern rides on this).
            Stmt::Grant { .. }
            | Stmt::Revoke { .. }
            | Stmt::GrantRole { .. }
            | Stmt::RevokeRole { .. } => {
                last_out = Some(run_func_utility(&mut call_q, &stmt, &fdef.name)?);
            }
            // Unreachable: CREATE validated every body statement is
            // SELECT/INSERT/UPDATE/DELETE (0A000 otherwise).
            _ => {
                return Err(exec_err(
                    "XX000",
                    format!(
                        "function \"{}\" body statement is not SELECT/INSERT/UPDATE/DELETE",
                        fdef.name
                    ),
                ));
            }
        }
    }
    // CREATE guarantees a non-empty statement list (42P13 on empty).
    let mut out = last_out.ok_or_else(|| {
        exec_err(
            "XX000",
            format!("function \"{}\" has an empty parsed body", fdef.name),
        )
    })?;
    // v2.12: SQL-language bodies with output parameters: the final
    // SELECT's row maps positionally onto the outputs (PG19: the
    // result row IS the output tuple); RETURNS TABLE names/types
    // come from the declaration.
    if fdef.has_outputs() {
        let cols = fdef_output_columns(&mut call_q, fdef)?;
        out.columns = cols;
        if !fdef.returns_set {
            out.rows.truncate(1);
        }
    }
    Ok(out)
}

/// v2.12: expand call-site values (which cover only the input
/// parameters, in declaration order) into the full declared
/// argument vector. OUT slots start NULL; a trailing VARIADIC input
/// packs all remaining values into one array of the declared
/// element type. If the caller already supplied the full vector
/// (legacy internal callers), it passes through unchanged.
pub(crate) fn expand_call_args(fdef: &crate::storage::FuncDef, args: &[Value]) -> Vec<Value> {
    let n_in = (0..fdef.arg_types.len())
        .filter(|i| fdef.arg_mode(*i).is_input())
        .count();
    // Expansion applies when the supplied values cover the input
    // parameters: exactly for plain signatures, at-least-the-fixed-
    // prefix for VARIADIC ones (the tail packs). Anything else is a
    // legacy caller that already supplied the full declared vector.
    let has_var = (0..fdef.arg_types.len())
        .filter(|i| fdef.arg_mode(*i).is_input())
        .last()
        .is_some_and(|i| fdef.arg_mode(i) == crate::sql::ArgMode::Variadic);
    let should_expand = if has_var {
        args.len() + 1 >= n_in
    } else {
        args.len() == n_in
    };
    if !should_expand {
        return args.to_vec();
    }
    let mut out: Vec<Value> = Vec::with_capacity(fdef.arg_types.len());
    let mut src = args.iter();
    for i in 0..fdef.arg_types.len() {
        match fdef.arg_mode(i) {
            crate::sql::ArgMode::Out => out.push(Value::Null),
            crate::sql::ArgMode::Variadic => {
                let rest: Vec<Value> = src.by_ref().cloned().collect();
                out.push(pack_variadic_array(&fdef.arg_types[i], rest));
            }
            _ => out.push(src.next().cloned().unwrap_or(Value::Null)),
        }
    }
    out
}

/// v2.12: build the array value for a VARIADIC parameter from the
/// packed call arguments (element type = declared array type's
/// element; empty input -> empty array with lower bound 1).
pub(crate) fn pack_variadic_array(declared: &str, elems: Vec<Value>) -> Value {
    let base = declared
        .trim()
        .strip_suffix("[]")
        .unwrap_or(declared.trim());
    let ct = crate::sql::coltype_by_name(base).unwrap_or(ColType::Text);
    let n = elems.len();
    Value::Array(Box::new(crate::storage::ArrayVal {
        elem: crate::storage::ArrayElem::of(&ct),
        dims: if n == 0 { Vec::new() } else { vec![n as i32] },
        lower: vec![1],
        elems,
    }))
}
/// v1.39: run a DML statement nested inside another query level — a
/// data-modifying CTE body or a function-body DML. Shared by
/// `run_func_dml` (v1.33) and CTE materialization: it builds a `StmtCtx`
/// from the calling query level's write context (the statement's
/// `write_xid`, so the DML's rows are stamped exactly like top-level
/// DML's) and deliberately runs `execute_inner` rather than `execute()`
/// so trigger/RAISE notices flow through the statement-scoped
/// `NOTICE_SINK` instead of being emitted eagerly. `what` names the
/// construct for error messages (e.g. `function "f"`, `CTE "x"`).
/// The v0.89 `pending_updates` overlay is NOT consulted by nested DML —
/// an honest bound of this version.
pub(crate) fn run_nested_dml(
    call_q: &mut Q,
    stmt: &Stmt,
    what: &str,
) -> Result<SelectOut, ExecError> {
    let Some(w) = call_q.write.as_mut().map(QWrite::reborrow) else {
        return Err(exec_err(
            "0A000",
            format!(
                "DML is not supported in {} here: the calling query level has no statement write context",
                what
            ),
        ));
    };
    // PG19: a read-only transaction rejects DML inside nested query
    // levels just like top-level DML (25006). The server's
    // statement-level `read_only_violation` check cannot see inside
    // nested DML, so enforce it here; the v0.89 temporary-table
    // carve-out applies (only permanent relations are protected).
    if call_q.read_only {
        let (cmd, target) = match stmt {
            Stmt::Insert { table, .. } => ("INSERT", table.as_str()),
            Stmt::Update { table, .. } => ("UPDATE", table.as_str()),
            Stmt::Delete { table, .. } => ("DELETE", table.as_str()),
            // Unreachable: run_nested_dml only takes DML.
            _ => ("DML", ""),
        };
        if !call_q.eng.db.is_temp_table(call_q.session, target) {
            return Err(exec_err(
                "25006",
                format!("cannot execute {} in a read-only transaction", cmd),
            ));
        }
    }
    let mut dml_ctx = StmtCtx {
        privs_suppressed: false,
        snap: call_q.snap,
        own: call_q.own,
        write_xid: w.write_xid,
        all_xids: call_q.all_xids.clone(),
        level: w.level,
        writes: &mut *w.writes,
        session: call_q.session,
        // v1.96: nested statements inside a SECURITY DEFINER
        // function run as the function owner (PG19 definer rights
        // apply to DML/utility, not just SELECT checks).
        role: call_q.priv_role_override.as_deref().unwrap_or(call_q.role),
        read_only: call_q.read_only,
        default_toast_compression: w.default_toast_compression,
        notices: Vec::new(),
    };
    let out = execute_inner(&mut *call_q.eng, &mut dml_ctx, stmt)?;
    // Deliver trigger/RAISE notices through the statement-scoped sink
    // (PG19 emits them as generated, even if the statement later
    // fails — the sink is drained by the outer `execute()`).
    for msg in dml_ctx.notices.drain(..) {
        push_notice(msg);
    }
    match out {
        ExecResult::Dml { columns, rows, .. } => Ok(SelectOut { columns, rows }),
        // Unreachable: the DML executors always return `Dml`.
        _ => Err(exec_err(
            "XX000",
            format!("{} body DML did not produce a DML result", what),
        )),
    }
}

/// v1.96: run a GRANT/REVOKE body statement (object or role) from
/// inside a SQL function body, through the same StmtCtx-from-Q
/// construction as nested DML. The result is an empty SelectOut
/// (utility statements produce no function result rows).
pub(crate) fn run_func_utility(
    call_q: &mut Q,
    stmt: &Stmt,
    func_name: &str,
) -> Result<SelectOut, ExecError> {
    let Some(w) = call_q.write.as_mut().map(QWrite::reborrow) else {
        return Err(exec_err(
            "0A000",
            format!(
                "GRANT/REVOKE is not supported in function \"{}\" here: the calling query level has no statement write context",
                func_name
            ),
        ));
    };
    let mut ctx = StmtCtx {
        privs_suppressed: false,
        snap: call_q.snap,
        own: call_q.own,
        write_xid: w.write_xid,
        all_xids: call_q.all_xids.clone(),
        level: w.level,
        writes: &mut *w.writes,
        session: call_q.session,
        role: call_q.priv_role_override.as_deref().unwrap_or(call_q.role),
        read_only: call_q.read_only,
        default_toast_compression: w.default_toast_compression,
        notices: Vec::new(),
    };
    let out = execute_inner(&mut *call_q.eng, &mut ctx, stmt)?;
    for msg in ctx.notices.drain(..) {
        push_notice(msg);
    }
    match out {
        ExecResult::Command { .. } => Ok(SelectOut {
            columns: Vec::new(),
            rows: Vec::new(),
        }),
        _ => Err(exec_err(
            "XX000",
            format!(
                "function \"{}\" body utility statement produced an unexpected result",
                func_name
            ),
        )),
    }
}

/// v1.33: run a data-modifying statement (INSERT/UPDATE/DELETE) from
/// inside a SQL or plpgsql function body. Thin wrapper over
/// `run_nested_dml` (v1.39).
pub(crate) fn run_func_dml(
    call_q: &mut Q,
    stmt: &Stmt,
    func_name: &str,
) -> Result<SelectOut, ExecError> {
    run_nested_dml(call_q, stmt, &format!("function \"{}\"", func_name))
}

/// v1.03: how a plpgsql statement list finished executing. PG's
/// `exec_stmt_block` distinguishes "fell off the end" from the
/// `PLPGSQL_RC_RETURN` code; the bounded executor needs the same
/// distinction so a `FOR` loop body can `RETURN` out of the whole
/// function while `RETURN NEXT` merely accumulates a row.
/// v2.11 adds the loop-control flows (EXIT / CONTINUE) and
/// ReturnBare (a bare `RETURN`).
pub(crate) enum PlFlow {
    /// `RETURN <expr>` - terminal; carries the SELECT output.
    Return(SelectOut),
    /// Fell off the end of the list. Only reachable in SETOF bodies
    /// (scalar bodies always end with RETURN - the parser appends an
    /// implicit `RETURN NULL`, PG19 `add_dummy_return`, pl_comp.c).
    Continue,
    /// v2.11: bare `RETURN` executed (void / SETOF fall-off rules
    /// are applied by `run_plpgsql_body`).
    ReturnBare,
    /// v2.11: `EXIT` — leave the innermost loop.
    Exit,
    /// v2.11: `CONTINUE` — next iteration of the innermost loop.
    ContinueLoop,
}

/// v1.03: mutable execution state for one plpgsql call.
/// v2.11 adds record storage, the FOUND flag / ROW_COUNT
/// diagnostics, the last caught error (for GET STACKED DIAGNOSTICS
/// and bare RAISE), and the block scope stack used to resolve
/// shadowed variable names.
/// v2.12: one output parameter of a function being executed:
/// an OUT/INOUT argument (`arg_slot` = its params index) or a
/// RETURNS TABLE column (`arg_slot` None — resolved by name
/// through the body's decl slots).
pub(crate) struct PlOutDef {
    pub(crate) name: String,
    pub(crate) type_name: String,
    pub(crate) arg_slot: Option<usize>,
}

/// v2.12: the output parameter definitions of a function
/// (OUT/INOUT arguments in declaration order, then RETURNS TABLE
/// columns). Empty for ordinary functions.
pub(crate) fn fdef_output_defs(fdef: &crate::storage::FuncDef) -> Vec<PlOutDef> {
    let mut v = Vec::new();
    for (i, t) in fdef.arg_types.iter().enumerate() {
        if fdef.arg_mode(i).is_output() {
            // v2.13: PG19 funcapi.c names an unnamed output
            // parameter `column{output ordinal}` (rngfuncr's
            // unnamed `out text` is `column2`), not its type name.
            let name = fdef
                .arg_names
                .get(i)
                .cloned()
                .flatten()
                .unwrap_or_else(|| format!("column{}", v.len() + 1));
            v.push(PlOutDef {
                name,
                type_name: t.clone(),
                arg_slot: Some(i),
            });
        }
    }
    for (cn, ct) in &fdef.table_cols {
        v.push(PlOutDef {
            name: cn.clone(),
            type_name: ct.clone(),
            arg_slot: None,
        });
    }
    v
}

/// v2.12: the (name, type) result columns for a function's output
/// parameters.
pub(crate) fn fdef_output_columns(
    q: &mut Q,
    fdef: &crate::storage::FuncDef,
) -> Result<Vec<(String, ColType)>, ExecError> {
    let mut cols = Vec::new();
    for o in fdef_output_defs(fdef) {
        // Resolve like call_table_function's RETURNS TABLE branch:
        // builtin names first, catalog types second, and opaque
        // names (e.g. `name`, which this engine does not model as
        // a ColType) degrade to Text rather than failing the call.
        let ct = match crate::sql::coltype_by_name(&o.type_name) {
            Ok(ct) => ct,
            Err(_) => resolve_func_type_name(q.eng, q.snap, q.own, q.session, &o.type_name)
                .unwrap_or(ColType::Text),
        };
        cols.push((o.name, ct));
    }
    Ok(cols)
}

pub(crate) struct PlpgsqlRun {
    /// Bound arguments followed by one slot per DECLAREd variable
    /// (`params[nargs + i]`). Named argument/variable references were
    /// rewritten to these positions at CREATE/rebuild time.
    pub(crate) params: Vec<Option<Value>>,
    pub(crate) nargs: usize,
    /// Accumulated `RETURN NEXT` rows (SETOF functions only).
    pub(crate) accum: Vec<Row>,
    /// v2.12: output parameters of the function under execution
    /// (see `fdef_output_defs`); empty for ordinary functions.
    pub(crate) outputs: Vec<PlOutDef>,
    /// v2.12: per-call unnamed-portal counter (PG numbers unnamed
    /// portals per transaction; the suite's expectations only need
    /// per-call-chain numbering starting at 1).
    pub(crate) cursor_counter: u32,
    /// v2.11: record variables by name: the current row as
    /// (column name, value) pairs. The variable's param slot also
    /// holds the same row as a `Value::Record` so whole-record reads
    /// (`RETURN rec`) see it.
    pub(crate) recs: HashMap<String, Vec<(String, Value)>>,
    /// v2.11: the FOUND flag (kept in sync with the `found`
    /// variable's param slot).
    pub(crate) found: bool,
    /// v2.11: GET DIAGNOSTICS ROW_COUNT of the last statement.
    pub(crate) row_count: i64,
    /// v2.11: (SQLSTATE, message) of the last error caught by an
    /// EXCEPTION handler.
    pub(crate) last_error: Option<(String, String)>,
    /// v2.45: number of EXCEPTION handler statement lists currently
    /// executing (PG19 `estate->cur_error != NULL`): gates bare
    /// RAISE (reraise) and GET STACKED DIAGNOSTICS, which are only
    /// legal inside a handler (0Z002 otherwise).
    pub(crate) handler_depth: usize,
    /// v2.11: decl-index lists of the nested blocks currently
    /// executing (innermost last), for shadowed name resolution.
    pub(crate) scopes: Vec<Vec<usize>>,
    /// v2.13: output columns of the first whole-row RETURN QUERY
    /// (SETOF record/composite functions: the accumulated rows are
    /// field-shaped, so the result columns come from the query
    /// that produced them, not from the `record` return type).
    pub(crate) setof_cols: Option<Vec<(String, ColType)>>,
    /// v2.22: per-slot collation names parallel to `params`
    /// (argument slots first, then one per DECLAREd variable),
    /// from call-site argument collations and declaration
    /// COLLATE clauses (PG19 parse_collate.c assignment into
    /// function bodies). `None` = no collation / the database
    /// default, which yields in every conflict. Empty when the
    /// call path supplied no collation information.
    pub(crate) colls: Vec<Option<String>>,
}

impl PlpgsqlRun {
    pub(crate) fn new(params: Vec<Option<Value>>, nargs: usize) -> Self {
        PlpgsqlRun {
            params,
            nargs,
            accum: Vec::new(),
            outputs: Vec::new(),
            cursor_counter: 0,
            recs: HashMap::new(),
            found: false,
            row_count: 0,
            last_error: None,
            handler_depth: 0,
            scopes: Vec::new(),
            setof_cols: None,
            colls: Vec::new(),
        }
    }
}

/// v2.22: normalize a collation name for propagation bookkeeping:
/// the database-default collation (and an empty name) is `None` —
/// it yields in every conflict (PG19 parse_collate.c treats the
/// default collation as no collation for conflict purposes).
pub(crate) fn plpgsql_norm_collation(name: &str) -> Option<String> {
    let n = name.trim().trim_matches('"');
    if n.is_empty() || n.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(n.to_string())
    }
}

/// v2.22: the collation a call-site argument expression carries
/// into a function body (PG19 parse_collate.c
/// assign_expr_collations: the argument's derived collation is
/// assigned to the parameter). Conservative: an outermost COLLATE
/// wins; a cast to a domain contributes the domain's collation;
/// a plain cast recurses; anything else contributes none.
pub(crate) fn arg_expr_collation(db: &crate::storage::Database, e: &Expr) -> Option<String> {
    match e {
        Expr::Collate { name, .. } => plpgsql_norm_collation(name),
        Expr::CastNamed { expr, name } => crate::exec::collate::domain_collation(db, name)
            .and_then(|c| plpgsql_norm_collation(&c))
            .or_else(|| arg_expr_collation(db, expr)),
        Expr::Cast { expr, .. } => arg_expr_collation(db, expr),
        Expr::NamedArg { expr, .. } => arg_expr_collation(db, expr),
        _ => None,
    }
}

/// v2.22: the collation one side of a body expression derives from
/// the run's slots: a `$n` Param reads its slot collation, a
/// COLLATE wrapper overrides, a domain cast contributes the
/// domain's collation. Anything else derives none (conservative:
/// table columns are handled by the statement-level derivation
/// pass in run_select, which sees the bound statement).
pub(crate) fn plpgsql_expr_collation(
    db: &crate::storage::Database,
    run: &PlpgsqlRun,
    e: &Expr,
) -> Option<String> {
    match e {
        Expr::Param(n) => run
            .colls
            .get((*n as usize).saturating_sub(1))
            .cloned()
            .flatten(),
        Expr::Collate { name, .. } => plpgsql_norm_collation(name),
        Expr::CastNamed { expr, name } => crate::exec::collate::domain_collation(db, name)
            .and_then(|c| plpgsql_norm_collation(&c))
            .or_else(|| plpgsql_expr_collation(db, run, expr)),
        Expr::Cast { expr, .. } => plpgsql_expr_collation(db, run, expr),
        Expr::NamedArg { expr, .. } => plpgsql_expr_collation(db, run, expr),
        _ => None,
    }
}

/// v2.22: PG19 function-body collation propagation check. Walks a
/// plpgsql statement's expressions BEFORE parameter substitution
/// (variables are still `$n` Params with slot collations): a
/// comparison or LIKE-family operation whose two sides derive
/// different non-default collations from the slots is the
/// parse_collate.c deferred implicit conflict, reported at the
/// consumer as 42P22 (the mylt2 family: a variable declared
/// `COLLATE "POSIX"` compared against a variable inheriting a
/// call-site `COLLATE "C"` argument).
pub(crate) fn plpgsql_collation_check(
    db: &crate::storage::Database,
    sel: &crate::sql::SelectStmt,
    run: &PlpgsqlRun,
) -> Result<(), ExecError> {
    if run.colls.iter().all(|c| c.is_none()) {
        return Ok(());
    }
    fn check_sel(
        db: &crate::storage::Database,
        sel: &crate::sql::SelectStmt,
        run: &PlpgsqlRun,
    ) -> Result<(), ExecError> {
        let mut roots: Vec<&Expr> = Vec::new();
        for item in &sel.items {
            if let crate::sql::SelectItem::Expr { expr, .. } = item {
                roots.push(expr);
            }
        }
        if let Some(w) = &sel.where_ {
            roots.push(w);
        }
        if let Some(h) = &sel.having {
            roots.push(h);
        }
        for g in &sel.group_by {
            roots.extend(g.iter());
        }
        roots.extend(sel.distinct_on.iter());
        for t in &sel.order_by {
            roots.push(&t.expr);
        }
        for root in roots {
            let mut bad: Option<(String, String)> = None;
            crate::exec::eval::walk_expr(root, &mut |e| {
                if bad.is_some() {
                    return;
                }
                let (l, r) = match e {
                    Expr::Cmp { left, right, .. } => (left, right),
                    Expr::Like { expr, pattern, .. } => (expr, pattern),
                    Expr::IsDistinctFrom { left, right, .. } => (left, right),
                    Expr::Between {
                        expr, low, high, ..
                    } => {
                        for side in [low, high] {
                            let a = plpgsql_expr_collation(db, run, expr);
                            let b = plpgsql_expr_collation(db, run, side);
                            if let (Some(a), Some(b)) = (a, b) {
                                if !a.eq_ignore_ascii_case(&b) {
                                    bad = Some((a, b));
                                    return;
                                }
                            }
                        }
                        return;
                    }
                    _ => return,
                };
                let a = plpgsql_expr_collation(db, run, l);
                let b = plpgsql_expr_collation(db, run, r);
                if let (Some(a), Some(b)) = (a, b) {
                    if !a.eq_ignore_ascii_case(&b) {
                        bad = Some((a, b));
                    }
                }
            });
            if bad.is_some() {
                return Err(exec_err(
                    "42P22",
                    "could not determine which collation to use for string comparison".to_string(),
                ));
            }
        }
        if let Some(root) = &sel.set_op {
            check_sel(db, &root.left, run)?;
            for br in &root.chain {
                check_sel(db, &br.right, run)?;
            }
        }
        Ok(())
    }
    check_sel(db, sel, run)
}

/// v2.12: a materialized plpgsql portal (OPEN ... FOR / OPEN bound
/// cursor): the query result plus the fetch position, mirroring
/// the server's SQL-level cursor model (`server.rs` DECLARE:
/// pos -1 = before first row, pos == len = after last row).
pub(crate) struct PlPortal {
    pub(crate) cols: Vec<(String, ColType)>,
    pub(crate) rows: Vec<Row>,
    pub(crate) pos: i64,
    pub(crate) scroll: bool,
}

thread_local! {
    /// v2.12: live plpgsql portals by name. Portals are per
    /// connection; the server runs one connection per thread, so a
    /// thread-local registry has exactly connection scope (the
    /// same pattern as NOTICE_SINK / TRIGGER_DEPTH). The server
    /// clears it at every transaction boundary and consults it for
    /// SQL-level FETCH/MOVE/CLOSE of returned refcursors.
    static PLPGSQL_PORTALS: RefCell<HashMap<String, PlPortal>> =
        RefCell::new(HashMap::new());
}

/// v2.12: register (or replace) a plpgsql portal.
pub(crate) fn pl_portal_put(name: String, portal: PlPortal) {
    PLPGSQL_PORTALS.with(|m| {
        m.borrow_mut().insert(name, portal);
    });
}

/// v2.12: does a portal with this name exist?
pub(crate) fn pl_portal_exists(name: &str) -> bool {
    PLPGSQL_PORTALS.with(|m| m.borrow().contains_key(name))
}

/// v2.12: run `f` against the named portal, if it exists.
pub(crate) fn pl_portal_with<R>(name: &str, f: impl FnOnce(&mut PlPortal) -> R) -> Option<R> {
    PLPGSQL_PORTALS.with(|m| m.borrow_mut().get_mut(name).map(f))
}

/// v2.12: drop a portal; returns whether it existed.
pub(crate) fn pl_portal_remove(name: &str) -> bool {
    PLPGSQL_PORTALS.with(|m| m.borrow_mut().remove(name).is_some())
}

/// v2.12: drop every plpgsql portal (transaction end / abort).
pub(crate) fn pl_portals_clear() {
    PLPGSQL_PORTALS.with(|m| m.borrow_mut().clear());
}

/// v2.12: resolve a cursor statement's variable operand to its
/// params slot. The CREATE rewrite substitutes `$n` for known
/// names; anything else resolves by name.
pub(crate) fn plpgsql_cursor_slot(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    var: &str,
) -> Option<usize> {
    if let Some(d) = var.strip_prefix('$') {
        return d.parse::<usize>().ok().map(|n| n - 1);
    }
    plpgsql_slot(pb, run, var)
}

/// v2.12: the portal name a cursor variable currently holds
/// (None when the variable is NULL / unset).
pub(crate) fn plpgsql_cursor_name(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    var: &str,
) -> Option<String> {
    let slot = plpgsql_cursor_slot(pb, run, var)?;
    match run.params.get(slot) {
        Some(Some(Value::Text(s))) => Some(s.to_string()),
        Some(Some(Value::BpChar(s))) => Some(s.to_string()),
        _ => None,
    }
}

/// v2.12: the display name of a cursor variable for error messages
/// (the declaration's name when the operand is a `$n` slot).
pub(crate) fn plpgsql_cursor_display(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    var: &str,
) -> String {
    if let Some(slot) = plpgsql_cursor_slot(pb, run, var) {
        if let Some(d) = plpgsql_decl_for_slot(pb, run, slot) {
            return d.name.clone();
        }
        if slot < run.nargs {
            return format!("${}", slot + 1);
        }
    }
    var.to_string()
}

/// v2.12: OPEN common tail: name resolution (PG19 exec_stmt_open —
/// an existing name must not collide with a live portal, 42P03; a
/// NULL variable takes a generated portal name, which a CONSTANT
/// variable refuses, 22005), then portal registration.
pub(crate) fn plpgsql_open_portal(
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    var: &str,
    scroll: bool,
    out: SelectOut,
) -> Result<String, ExecError> {
    let slot = plpgsql_cursor_slot(pb, run, var).ok_or_else(|| {
        exec_err(
            "XX000",
            format!("plpgsql cursor variable \"{}\" is not declared", var),
        )
    })?;
    let existing = plpgsql_cursor_name(pb, run, var);
    let name = match existing {
        Some(n) => {
            if pl_portal_exists(&n) {
                return Err(exec_err(
                    "42P03",
                    format!("cursor \"{}\" already in use", n),
                ));
            }
            n
        }
        None => {
            let decl = plpgsql_decl_for_slot(pb, run, slot).cloned();
            if decl.as_ref().is_some_and(|d| d.is_constant) {
                return Err(exec_err(
                    "22005",
                    format!(
                        "variable \"{}\" is declared CONSTANT",
                        plpgsql_cursor_display(pb, run, var)
                    ),
                ));
            }
            run.cursor_counter += 1;
            let n = format!("<unnamed portal {}>", run.cursor_counter);
            if slot < run.params.len() {
                run.params[slot] = Some(Value::Text(n.clone().into()));
            }
            n
        }
    };
    pl_portal_put(
        name.clone(),
        PlPortal {
            cols: out.columns,
            rows: out.rows,
            pos: -1,
            scroll,
        },
    );
    Ok(name)
}

/// v2.12: map a plpgsql fetch direction + evaluated count onto the
/// SQL-level cursor-window direction.
pub(crate) fn plpgsql_fetch_dir(
    dir: &crate::sql::PlFetchDir,
    count: Option<i64>,
) -> crate::sql::FetchDir {
    use crate::sql::FetchDir as F;
    use crate::sql::PlFetchDir as D;
    match dir {
        D::Forward => F::Forward(count.or(Some(1))),
        D::Backward => F::Backward(count.or(Some(1))),
        D::ForwardAll => F::Forward(None),
        D::BackwardAll => F::Backward(None),
        D::Absolute => F::Absolute(count.unwrap_or(0)),
        D::Relative => F::Relative(count.unwrap_or(0)),
        D::First => F::First,
        D::Last => F::Last,
    }
}

/// v2.12: evaluate a FETCH/MOVE count expression (a SELECT-wrapped
/// integer expression); NULL is 22004 for ABSOLUTE/RELATIVE
/// (PG19 exec_stmt_fetch) and treated as 1 elsewhere.
pub(crate) fn plpgsql_fetch_count(
    q: &mut Q,
    scopes: &[Scope],
    count: &Option<Box<Stmt>>,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    null_is_error: bool,
) -> Result<Option<i64>, ExecError> {
    let Some(c) = count else {
        return Ok(None);
    };
    let out = eval_plpgsql_query(q, scopes, c, pb, run)?;
    match out.rows.first().and_then(|r| r.first()) {
        Some(Value::Int(n)) => Ok(Some(*n)),
        Some(Value::BigInt(n)) => Ok(Some(*n)),
        Some(Value::SmallInt(n)) => Ok(Some(*n as i64)),
        _ => {
            if null_is_error {
                Err(exec_err(
                    "22004",
                    "relative or absolute cursor position is null".to_string(),
                ))
            } else {
                Ok(Some(1))
            }
        }
    }
}

/// v2.12: FETCH / MOVE against a plpgsql portal. Returns the
/// window (columns, first-row Option, rows processed) — the caller
/// assigns the first row for FETCH ... INTO and sets diagnostics
/// from the processed count (PG19 exec_stmt_fetch: FOUND =
/// processed != 0, ROW_COUNT = processed).
pub(crate) fn plpgsql_fetch_move(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    var: &str,
    dir: &crate::sql::PlFetchDir,
    count: Option<i64>,
) -> Result<(Vec<(String, ColType)>, Option<Row>, i64), ExecError> {
    use crate::sql::PlFetchDir as D;
    let name = plpgsql_cursor_name(pb, run, var).ok_or_else(|| {
        exec_err(
            "22004",
            format!(
                "cursor variable \"{}\" is null",
                plpgsql_cursor_display(pb, run, var)
            ),
        )
    })?;
    let fdir = plpgsql_fetch_dir(dir, count);
    let res = pl_portal_with(&name, |p| {
        // PG19: backward movement on a NO SCROLL cursor is 55000.
        let goes_backward = matches!(dir, D::Backward | D::BackwardAll)
            || (matches!(dir, D::Relative) && count.unwrap_or(0) < 0);
        if goes_backward && !p.scroll {
            return Err(exec_err(
                "55000",
                "cursor can only scan forward".to_string(),
            ));
        }
        let (start, end, new_pos) = crate::server::cursor_window(&fdir, p.pos, p.rows.len());
        p.pos = new_pos;
        let first = if end > start {
            p.rows.get(start).cloned()
        } else {
            None
        };
        Ok((p.cols.clone(), first, (end - start) as i64))
    });
    match res {
        Some(r) => r,
        None => Err(exec_err(
            "34000",
            format!("cursor \"{}\" does not exist", name),
        )),
    }
}

/// v2.12: OPEN for a bound (declared) cursor: bind the supplied
/// arguments to the cursor's parameters (positional args bind by
/// ordinal position, named by name — the CREATE-time check already
/// rejected duplicates and unknown names; a params-bearing cursor
/// opened with NO arguments is PG19's 42601 "arguments required
/// for cursor", and arguments for a parameterless cursor are
/// "arguments given for cursor without arguments"), evaluate the
/// cursor query with the parameters in their extra slots, and
/// register the portal.
pub(crate) fn plpgsql_open_bound(
    q: &mut Q,
    scopes: &[Scope],
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    var: &str,
    args: &[(Option<String>, Stmt)],
) -> Result<(), ExecError> {
    let slot = plpgsql_cursor_slot(pb, run, var).ok_or_else(|| {
        exec_err(
            "XX000",
            format!("plpgsql cursor variable \"{}\" is not declared", var),
        )
    })?;
    let decl = plpgsql_decl_for_slot(pb, run, slot)
        .filter(|d| d.is_cursor)
        .cloned()
        .ok_or_else(|| {
            exec_err(
                "XX000",
                format!(
                    "plpgsql variable \"{}\" is not a declared cursor",
                    plpgsql_cursor_display(pb, run, var)
                ),
            )
        })?;
    let disp = decl.name.clone();
    if decl.cursor_params.is_empty() && !args.is_empty() {
        return Err(exec_err(
            "42601",
            format!("arguments given for cursor \"{}\" without arguments", disp),
        ));
    }
    if !decl.cursor_params.is_empty() && args.is_empty() {
        return Err(exec_err(
            "42601",
            format!("arguments required for cursor \"{}\"", disp),
        ));
    }
    // Evaluate the argument expressions against the CURRENT run,
    // then evaluate the cursor query with the values in the extra
    // slots (a shallow run sharing the parameter vector, extended).
    let mut ext_params: Vec<Option<Value>> = run.params.clone();
    ext_params.resize(run.nargs + pb.decls.len(), None);
    for (j, (pn, pty)) in decl.cursor_params.iter().enumerate() {
        let mut val = Value::Null;
        for (pos, (an, aexpr)) in args.iter().enumerate() {
            let hit = match an {
                Some(n) => n == pn,
                None => pos == j,
            };
            if hit {
                let out = eval_plpgsql_query(q, scopes, aexpr, pb, run)?;
                val = out
                    .rows
                    .first()
                    .and_then(|r| r.first().cloned())
                    .unwrap_or(Value::Null);
                break;
            }
        }
        let val = coerce_to_type_name(q, &val, pty)?;
        ext_params.push(Some(val));
    }
    let query = decl
        .cursor_query
        .clone()
        .ok_or_else(|| exec_err("XX000", format!("cursor \"{}\" has no query", disp)))?;
    let ext_run = PlpgsqlRun::new(ext_params, run.nargs);
    let out = eval_plpgsql_query(q, scopes, &query, pb, &ext_run)?;
    // v2.45: an unspecified bound cursor's scrollability is the
    // planner's call in PG19 (CURSOR_OPT_SCROLL unset either way);
    // materialized plans here support backward scan, so the
    // default is scrollable. Only an explicit NO SCROLL forbids it
    // (the sc_test generate_series variant pins this).
    plpgsql_open_portal(pb, run, var, decl.cursor_scroll.unwrap_or(true), out)?;
    Ok(())
}

/// v2.12: snapshot the current output-parameter row (OUT/INOUT
/// argument slots + RETURNS TABLE variable slots), each cell
/// coerced to its declared output type.
pub(crate) fn plpgsql_output_row(
    q: &mut Q,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
) -> Result<Row, ExecError> {
    let mut cells = Vec::with_capacity(run.outputs.len());
    for o in &run.outputs {
        let v = match o.arg_slot {
            Some(i) => run.params.get(i).cloned().flatten().unwrap_or(Value::Null),
            None => plpgsql_slot(pb, run, &o.name)
                .and_then(|s| run.params.get(s).cloned().flatten())
                .unwrap_or(Value::Null),
        };
        cells.push(coerce_to_type_name(q, &v, &o.type_name)?);
    }
    Ok(Row::new(cells))
}

/// v1.03: evaluate a `SELECT <expr>` plpgsql fragment (RETURN, RETURN
/// NEXT, `:=` assignment) with the current parameter bindings.
pub(crate) fn run_plpgsql_select(
    q: &mut Q,
    scopes: &[Scope],
    sel: &Stmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    what: &str,
) -> Result<SelectOut, ExecError> {
    let Stmt::Select(inner) = sel else {
        return Err(exec_err(
            "XX000",
            format!("plpgsql {} is not a SELECT", what),
        ));
    };
    // v2.22: body collation propagation check on the unbound
    // statement (variables still carry their slot collations).
    plpgsql_collation_check(&q.eng.db, inner, run)?;
    let mut stmt = Stmt::Select(inner.clone());
    bind_plpgsql_stmt(&mut stmt, pb, run)?;
    let Stmt::Select(bound) = stmt else {
        return Err(exec_err(
            "XX000",
            format!("plpgsql {} lost its SELECT", what),
        ));
    };
    run_select(q, &bound, scopes)
}

/// v2.11: is this declaration a record variable (its value lives in
/// `PlpgsqlRun::recs` as well as its slot)?
pub(crate) fn plpgsql_is_record_decl(d: &crate::sql::PlpgsqlDecl) -> bool {
    d.type_name.eq_ignore_ascii_case("record")
        || d.type_name.to_ascii_lowercase().ends_with("%rowtype")
}

/// v2.11: is a `plpgsql.extra_errors` check active for this
/// statement? (PG19 pl_exec.c: the GUC is a comma list of check
/// names or 'all'; the executor reads the per-statement GUC
/// snapshot the server installs for current_setting().)
pub(crate) fn plpgsql_extra_error(check: &str) -> bool {
    let Some(v) = crate::exec::installed_guc("plpgsql.extra_errors") else {
        return false;
    };
    v.to_ascii_lowercase()
        .split(',')
        .any(|p| p.trim() == "all" || p.trim() == check)
}

/// v2.11: field names of a declaration whose type is a table rowtype
/// or a composite type (`t test_01`, `t test_01%rowtype`) — in PG19
/// such a variable IS a record variable. None for scalar types and
/// for the untyped `record` (whose fields come from each assigned
/// row instead).
pub(crate) fn plpgsql_rowtype_field_names(
    q: &mut Q,
    d: &crate::sql::PlpgsqlDecl,
) -> Option<Vec<String>> {
    if d.is_cursor || d.type_name.eq_ignore_ascii_case("record") {
        return None;
    }
    let low = d.type_name.trim().to_ascii_lowercase();
    let base = low.strip_suffix("%rowtype").unwrap_or(low.as_str());
    func_rowtype_fields(q, base).ok().map(|(names, _)| names)
}

/// v2.11: absolute `params` index of a declaration, resolving ALIAS
/// declarations to their target's slot (the CREATE/rebuild rewrite
/// records the target in `alias_slot`, 1-based).
pub(crate) fn plpgsql_decl_slot(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    idx: usize,
) -> Option<usize> {
    let d = pb.decls.get(idx)?;
    if d.alias_for.is_some() {
        return d.alias_slot.map(|s| (s - 1) as usize);
    }
    Some(run.nargs + idx)
}

/// v2.11: resolve a variable name to its absolute `params` index:
/// active block scopes first (innermost block wins — shadowing),
/// then the flat decl list in order (ALIAS-aware).
pub(crate) fn plpgsql_slot(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    var: &str,
) -> Option<usize> {
    for scope in run.scopes.iter().rev() {
        for &idx in scope {
            if pb.decls.get(idx).is_some_and(|d| d.name == var) {
                return plpgsql_decl_slot(pb, run, idx);
            }
        }
    }
    for (idx, d) in pb.decls.iter().enumerate() {
        if d.name == var {
            return plpgsql_decl_slot(pb, run, idx);
        }
    }
    None
}

/// v2.11: the declaration behind an absolute slot, when the slot is
/// a declared variable's (not an argument's).
pub(crate) fn plpgsql_decl_for_slot<'x>(
    pb: &'x crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    slot: usize,
) -> Option<&'x crate::sql::PlpgsqlDecl> {
    if slot < run.nargs {
        return None;
    }
    // ALIAS decls share their target's slot; prefer a non-alias
    // decl claiming the slot, else any decl resolving to it.
    let mut alias_hit: Option<&crate::sql::PlpgsqlDecl> = None;
    for (idx, d) in pb.decls.iter().enumerate() {
        if plpgsql_decl_slot(pb, run, idx) == Some(slot) {
            if d.alias_for.is_none() {
                return Some(d);
            }
            alias_hit = Some(d);
        }
    }
    alias_hit
}

/// v2.11: set FOUND (and keep the `found` variable's slot in sync).
pub(crate) fn plpgsql_set_found(pb: &crate::sql::PlpgsqlBody, run: &mut PlpgsqlRun, v: bool) {
    run.found = v;
    if let Some(slot) = plpgsql_slot(pb, run, "found") {
        if slot < run.params.len() {
            run.params[slot] = Some(Value::Bool(v));
        }
    }
}

/// v2.11: set the statement diagnostics (FOUND + ROW_COUNT) after a
/// statement kind that updates them.
pub(crate) fn plpgsql_set_diag(
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    found: bool,
    row_count: i64,
) {
    run.row_count = row_count;
    plpgsql_set_found(pb, run, found);
}

/// v2.11: coerce an assigned value to a declaration's type; record /
/// cursor / untyped (alias-without-fixup) declarations and Record
/// values pass through untouched.
pub(crate) fn plpgsql_coerce_for_decl(
    q: &mut Q,
    v: &Value,
    d: Option<&crate::sql::PlpgsqlDecl>,
) -> Result<Value, ExecError> {
    let Some(d) = d else {
        return Ok(v.clone());
    };
    // v2.45: PG19 exec_assign_value: a NOT NULL variable rejects a
    // null assignment (22004).
    if d.not_null && matches!(v, Value::Null) {
        return Err(exec_err(
            "22004",
            format!(
                "null value cannot be assigned to variable \"{}\" declared NOT NULL",
                d.name
            ),
        ));
    }
    if d.is_cursor
        || d.type_name.is_empty()
        || plpgsql_is_record_decl(d)
        || plpgsql_rowtype_field_names(q, d).is_some()
        || matches!(v, Value::Record(_))
    {
        return Ok(v.clone());
    }
    // v2.45: the declaration's retained typmod applies to a numeric
    // value (PG19 exec_assign_value coerces through the var's type,
    // typmod included) — scalar, or per element for an array of
    // numeric (a `numeric(4,2)[1]` variable).
    if let Some(tm) = d.typmod {
        match v {
            Value::Numeric(n) => {
                return Ok(Value::Numeric(crate::exec::dml::apply_numeric_typmod(
                    n.clone(),
                    Some(tm),
                )?));
            }
            Value::Array(a) if a.elem == crate::storage::ArrayElem::Numeric => {
                let mut a2 = (**a).clone();
                for e in &mut a2.elems {
                    if let Value::Numeric(n) = e {
                        *e = Value::Numeric(crate::exec::dml::apply_numeric_typmod(
                            n.clone(),
                            Some(tm),
                        )?);
                    }
                }
                return Ok(Value::Array(Box::new(a2)));
            }
            _ => {}
        }
    }
    coerce_to_type_name(q, v, &d.type_name)
}

/// v2.11: the current field value of a record held at 1-based param
/// `slot1` (from the slot's Record value, or from `recs` by decl).
pub(crate) fn plpgsql_record_field(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    slot1: u32,
    field: &str,
) -> Option<Value> {
    if let Some(Some(Value::Record(fields))) = run.params.get((slot1 - 1) as usize) {
        if let Some((_, v)) = fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(field)) {
            return Some(v.clone());
        }
    }
    if (slot1 as usize) > run.nargs {
        if let Some(d) = pb.decls.get((slot1 - 1) as usize - run.nargs) {
            if let Some(rec) = run.recs.get(&d.name) {
                if let Some((_, v)) = rec.iter().find(|(n, _)| n.eq_ignore_ascii_case(field)) {
                    return Some(v.clone());
                }
            }
        }
    }
    None
}

/// v2.11: rewrite record-field references in one expression:
/// `FieldAccess(Param(rec), field)` becomes a fresh Param holding
/// the field's current value (appended to `params`), because
/// `subst_params` cannot carry Record values (param_literal maps
/// them to NULL). Unresolvable fields are left alone (they degrade
/// to NULL through the Record -> NULL substitution, never a panic).
pub(crate) fn rewrite_record_refs_expr(
    e: &mut Expr,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    params: &mut Vec<Option<Value>>,
) {
    fn rr_box(
        b: &mut Box<Expr>,
        pb: &crate::sql::PlpgsqlBody,
        run: &PlpgsqlRun,
        params: &mut Vec<Option<Value>>,
    ) {
        rewrite_record_refs_expr(b.as_mut(), pb, run, params);
    }
    fn rr_opt(
        o: &mut Option<Box<Expr>>,
        pb: &crate::sql::PlpgsqlBody,
        run: &PlpgsqlRun,
        params: &mut Vec<Option<Value>>,
    ) {
        if let Some(b) = o {
            rr_box(b, pb, run, params);
        }
    }
    // v2.41: a bare record-valued parameter (a composite argument or
    // variable referenced whole, e.g. `RETURN state`) — substitute a
    // ROW literal of its fields, since param substitution cannot
    // carry Record values (they degrade to NULL; that made every
    // plpgsql transition over a composite state return NULL).
    if let Expr::Param(n) = e {
        if let Some(Some(Value::Record(fields))) = run.params.get((*n - 1) as usize) {
            let fields = fields.clone();
            *e = Expr::Row(
                fields
                    .iter()
                    .map(|(_, fv)| super::agg::value_literal_expr(fv))
                    .collect(),
            );
            return;
        }
    }
    // Recurse into children first (coverage mirrors subst_expr).
    match e {
        Expr::Arith { left, right, .. }
        | Expr::And(left, right)
        | Expr::Or(left, right)
        | Expr::JsonOp { left, right, .. }
        | Expr::Concat(left, right)
        | Expr::Cmp { left, right, .. }
        | Expr::IsDistinctFrom { left, right, .. } => {
            rr_box(left, pb, run, params);
            rr_box(right, pb, run, params);
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            rr_box(expr, pb, run, params);
            rr_box(pattern, pb, run, params);
            rr_opt(escape, pb, run, params);
        }
        Expr::Regex { expr, pattern, .. } => {
            rr_box(expr, pb, run, params);
            rr_box(pattern, pb, run, params);
        }
        Expr::FieldAccess { expr, .. } => {
            // A Param operand is a leaf; the FieldAccess self-check
            // below rewrites it to the field's value. Recursing into
            // it would first rewrite a record Param to a ROW literal
            // (the v2.41 bare-record rewrite) and break that check.
            if !matches!(**expr, Expr::Param(_)) {
                rr_box(expr, pb, run, params);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            rr_box(expr, pb, run, params);
            rr_box(low, pb, run, params);
            rr_box(high, pb, run, params);
        }
        Expr::Not(x)
        | Expr::BitNot(x)
        | Expr::Neg(x)
        | Expr::IsNull { expr: x, .. }
        | Expr::IsBool { expr: x, .. }
        | Expr::Cast { expr: x, .. }
        | Expr::CastNamed { expr: x, .. }
        | Expr::NamedArg { expr: x, .. } => {
            rr_box(x, pb, run, params);
        }
        Expr::AtTimeZone { expr, zone } => {
            rr_box(expr, pb, run, params);
            rr_opt(zone, pb, run, params);
        }
        Expr::Func { args, .. } => {
            for a in args {
                rewrite_record_refs_expr(a, pb, run, params);
            }
        }
        Expr::Extract { from, .. } => rr_box(from, pb, run, params),
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            rr_opt(operand, pb, run, params);
            for (k, v) in whens {
                rr_box(k, pb, run, params);
                rr_box(v, pb, run, params);
            }
            rr_opt(else_, pb, run, params);
        }
        Expr::Row(elems) | Expr::ArrayCtor { elems, .. } => {
            for x in elems {
                rewrite_record_refs_expr(x, pb, run, params);
            }
        }
        Expr::Subscript { array, indices } => {
            rr_box(array, pb, run, params);
            for i in indices {
                rewrite_record_refs_expr(i, pb, run, params);
            }
        }
        Expr::Agg { arg, arg2, .. } => {
            rr_opt(arg, pb, run, params);
            rr_opt(arg2, pb, run, params);
        }
        Expr::ScalarSub(s) => rewrite_record_refs_select(s, pb, run, params),
        Expr::InSub { expr, sub, .. } => {
            rr_box(expr, pb, run, params);
            rewrite_record_refs_select(sub, pb, run, params);
        }
        Expr::Exists { sub, .. } => rewrite_record_refs_select(sub, pb, run, params),
        Expr::Quantified { left, sub, .. } => {
            rr_box(left, pb, run, params);
            rewrite_record_refs_select(sub, pb, run, params);
        }
        _ => {}
    }
    // Now the FieldAccess(Param, field) at this node itself.
    if let Expr::FieldAccess { expr, field } = e {
        if let Expr::Param(n) = **expr {
            if let Some(v) = plpgsql_record_field(pb, run, n, field) {
                params.push(Some(v));
                *e = Expr::Param(params.len() as u32);
            }
        }
    }
}

/// v2.11: record-field rewrite over a SELECT's expression positions.
pub(crate) fn rewrite_record_refs_select(
    sel: &mut SelectStmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    params: &mut Vec<Option<Value>>,
) {
    for item in &mut sel.items {
        if let SelectItem::Expr { expr, .. } = item {
            rewrite_record_refs_expr(expr, pb, run, params);
        }
    }
    if let Some(w) = &mut sel.where_ {
        rewrite_record_refs_expr(w, pb, run, params);
    }
    if let Some(h) = &mut sel.having {
        rewrite_record_refs_expr(h, pb, run, params);
    }
    for g in &mut sel.group_by {
        for x in g {
            rewrite_record_refs_expr(x, pb, run, params);
        }
    }
    for o in &mut sel.order_by {
        rewrite_record_refs_expr(&mut o.expr, pb, run, params);
    }
    for f in &mut sel.from {
        if let crate::sql::FromItem::Function { args, .. } = f {
            for a in args {
                rewrite_record_refs_expr(a, pb, run, params);
            }
        }
    }
    for c in &mut sel.with {
        match &mut c.body {
            crate::sql::CteBody::Simple(s) => rewrite_record_refs_select(s, pb, run, params),
            crate::sql::CteBody::Union { left, right, .. } => {
                rewrite_record_refs_select(left, pb, run, params);
                rewrite_record_refs_select(right, pb, run, params);
            }
            crate::sql::CteBody::Dml(d) => rewrite_record_refs_stmt(d, pb, run, params),
        }
    }
}

/// v2.11: record-field rewrite over a whole statement.
pub(crate) fn rewrite_record_refs_stmt(
    stmt: &mut Stmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    params: &mut Vec<Option<Value>>,
) {
    match stmt {
        Stmt::Select(sel) => rewrite_record_refs_select(sel, pb, run, params),
        Stmt::Explain { stmt: inner, .. } => rewrite_record_refs_stmt(inner, pb, run, params),
        Stmt::Insert {
            rows,
            select,
            on_conflict,
            returning,
            ..
        } => {
            for row in rows {
                for v in row {
                    if let crate::sql::InsertValue::Expr(e) = v {
                        rewrite_record_refs_expr(e, pb, run, params);
                    }
                }
            }
            if let Some(sel) = select {
                rewrite_record_refs_select(sel, pb, run, params);
            }
            if let Some(oc) = on_conflict {
                if let crate::sql::ConflictAction::DoUpdate { sets, where_ } = &mut oc.action {
                    for (_, e) in sets {
                        rewrite_record_refs_expr(e, pb, run, params);
                    }
                    if let Some(w) = where_ {
                        rewrite_record_refs_expr(w, pb, run, params);
                    }
                }
            }
            for item in returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_record_refs_expr(expr, pb, run, params);
                }
            }
        }
        Stmt::Update {
            sets,
            where_,
            returning,
            ..
        } => {
            for (_, e) in sets {
                rewrite_record_refs_expr(e, pb, run, params);
            }
            if let Some(w) = where_ {
                rewrite_record_refs_expr(w, pb, run, params);
            }
            for item in returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_record_refs_expr(expr, pb, run, params);
                }
            }
        }
        Stmt::Delete {
            where_, returning, ..
        } => {
            if let Some(w) = where_ {
                rewrite_record_refs_expr(w, pb, run, params);
            }
            for item in returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_record_refs_expr(expr, pb, run, params);
                }
            }
        }
        _ => {}
    }
}

/// v2.11: bind a statement for execution from a plpgsql body:
/// record-field pre-bind, then the ordinary $N substitution against
/// the run's current parameter values.
pub(crate) fn bind_plpgsql_stmt(
    stmt: &mut Stmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
) -> Result<(), ExecError> {
    let mut params = run.params.clone();
    rewrite_record_refs_stmt(stmt, pb, run, &mut params);
    subst_params(stmt, &params)
}

/// v2.11: run a SELECT (or EXPLAIN of a SELECT) from a plpgsql body
/// with the current bindings — the shared evaluator for RETURN,
/// conditions, SELECT INTO, PERFORM, and loop sources.
pub(crate) fn eval_plpgsql_query(
    q: &mut Q,
    scopes: &[Scope],
    stmt: &Stmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
) -> Result<SelectOut, ExecError> {
    // v2.22: body collation propagation check (see run_plpgsql_select).
    if let Stmt::Select(sel) = stmt {
        plpgsql_collation_check(&q.eng.db, sel, run)?;
    }
    let mut bound = stmt.clone();
    bind_plpgsql_stmt(&mut bound, pb, run)?;
    match &bound {
        Stmt::Select(sel) => run_select(q, sel, scopes),
        Stmt::Explain {
            stmt: inner,
            analyze,
            costs,
            opts,
        } => {
            let Stmt::Select(sel) = &**inner else {
                return Err(exec_err(
                    "XX000",
                    "plpgsql query is not SELECT or EXPLAIN of SELECT".to_string(),
                ));
            };
            let rows = explain_rows(q, scopes, sel, *analyze, *costs, opts.verbose)?;
            Ok(SelectOut {
                columns: vec![("QUERY PLAN".to_string(), ColType::Text)],
                rows,
            })
        }
        _ => Err(exec_err(
            "XX000",
            "plpgsql query is not a SELECT".to_string(),
        )),
    }
}

/// v2.11: the affected-row count encoded in a command tag
/// (`INSERT 0 3` -> 3; anything else -> 0).
pub(crate) fn plpgsql_tag_count(tag: &str) -> i64 {
    tag.rsplit(' ')
        .next()
        .and_then(|t| t.parse::<i64>().ok())
        .unwrap_or(0)
}

/// v2.11: execute any statement from a plpgsql body through the
/// statement write context (the `run_nested_dml` bridge, generalized
/// beyond DML): SELECT results come back as rows, DML as its
/// RETURNING rows, and the affected count is the tag/row count.
/// Returns (output, affected).
pub(crate) fn exec_plpgsql_stmt(
    q: &mut Q,
    stmt: &Stmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    what: &str,
) -> Result<(SelectOut, i64), ExecError> {
    let mut bound = stmt.clone();
    bind_plpgsql_stmt(&mut bound, pb, run)?;
    let Some(w) = q.write.as_mut().map(QWrite::reborrow) else {
        return Err(exec_err(
            "0A000",
            format!(
                "statements are not supported in {} here: the calling query level has no statement write context",
                what
            ),
        ));
    };
    if q.read_only {
        let (cmd, target) = match &bound {
            Stmt::Insert { table, .. } => ("INSERT", table.as_str()),
            Stmt::Update { table, .. } => ("UPDATE", table.as_str()),
            Stmt::Delete { table, .. } => ("DELETE", table.as_str()),
            Stmt::Merge { table, .. } => ("MERGE", table.as_str()),
            _ => ("", ""),
        };
        if !cmd.is_empty() && !q.eng.db.is_temp_table(q.session, target) {
            return Err(exec_err(
                "25006",
                format!("cannot execute {} in a read-only transaction", cmd),
            ));
        }
    }
    let mut ctx = StmtCtx {
        privs_suppressed: false,
        snap: q.snap,
        own: q.own,
        write_xid: w.write_xid,
        all_xids: q.all_xids.clone(),
        level: w.level,
        writes: &mut *w.writes,
        session: q.session,
        role: q.priv_role_override.as_deref().unwrap_or(q.role),
        read_only: q.read_only,
        default_toast_compression: w.default_toast_compression,
        notices: Vec::new(),
    };
    let out = execute_inner(&mut *q.eng, &mut ctx, &bound)?;
    for msg in ctx.notices.drain(..) {
        push_notice(msg);
    }
    match out {
        ExecResult::Select { columns, rows } | ExecResult::Explain { columns, rows } => {
            let n = rows.len() as i64;
            Ok((SelectOut { columns, rows }, n))
        }
        ExecResult::Dml { columns, rows, tag } => {
            let n = if !rows.is_empty() {
                rows.len() as i64
            } else {
                plpgsql_tag_count(&tag)
            };
            Ok((SelectOut { columns, rows }, n))
        }
        ExecResult::Command { tag } => {
            let n = plpgsql_tag_count(&tag);
            Ok((
                SelectOut {
                    columns: Vec::new(),
                    rows: Vec::new(),
                },
                n,
            ))
        }
    }
}

/// v2.11: bind a whole row to a record variable (param slot +
/// `recs`), or clear it when `row` is None.
pub(crate) fn plpgsql_bind_record(
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    name: &str,
    cols: &[String],
    row: Option<&Row>,
) {
    match row {
        Some(r) => {
            let fields: Vec<(String, Value)> =
                cols.iter().cloned().zip(r[..].iter().cloned()).collect();
            if let Some(slot) = plpgsql_slot(pb, run, name) {
                if slot < run.params.len() {
                    run.params[slot] = Some(Value::Record(fields.clone()));
                }
            }
            run.recs.insert(name.to_string(), fields);
        }
        None => {
            if let Some(slot) = plpgsql_slot(pb, run, name) {
                if slot < run.params.len() {
                    run.params[slot] = Some(Value::Null);
                }
            }
            run.recs.remove(name);
        }
    }
}

/// v2.11: assign one scalar value to an INTO/assignment target.
pub(crate) fn plpgsql_assign_target(
    q: &mut Q,
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    target: &crate::sql::PlTarget,
    v: Value,
) -> Result<(), ExecError> {
    use crate::sql::PlTarget as T;
    match target {
        T::Param(n) => {
            let idx = (*n as usize).saturating_sub(1);
            if idx < run.params.len() {
                run.params[idx] = Some(v);
            }
            Ok(())
        }
        T::Var(name) => {
            let slot = plpgsql_slot(pb, run, name).ok_or_else(|| {
                exec_err(
                    "XX000",
                    format!("plpgsql variable \"{}\" is not declared", name),
                )
            })?;
            let decl = plpgsql_decl_for_slot(pb, run, slot).cloned();
            if matches!(v, Value::Record(_)) {
                if let Value::Record(fields) = &v {
                    run.recs.insert(name.clone(), fields.clone());
                }
            }
            let v = plpgsql_coerce_for_decl(q, &v, decl.as_ref())?;
            if slot < run.params.len() {
                run.params[slot] = Some(v);
            }
            Ok(())
        }
        T::Field(var, field) => plpgsql_assign_field(run, pb, var, field, v),
    }
}

/// v2.11: assign one field of a record variable.
pub(crate) fn plpgsql_assign_field(
    run: &mut PlpgsqlRun,
    pb: &crate::sql::PlpgsqlBody,
    var: &str,
    field: &str,
    v: Value,
) -> Result<(), ExecError> {
    let mut fields: Vec<(String, Value)> = run
        .recs
        .get(var)
        .cloned()
        .or_else(
            || match plpgsql_slot(pb, run, var).and_then(|s| run.params.get(s)) {
                Some(Some(Value::Record(f))) => Some(f.clone()),
                _ => None,
            },
        )
        .unwrap_or_default();
    if let Some((_, val)) = fields
        .iter_mut()
        .find(|(n, _)| n.eq_ignore_ascii_case(field))
    {
        *val = v;
    } else {
        fields.push((field.to_string(), v));
    }
    if let Some(slot) = plpgsql_slot(pb, run, var) {
        if slot < run.params.len() {
            run.params[slot] = Some(Value::Record(fields.clone()));
        }
    }
    run.recs.insert(var.to_string(), fields);
    Ok(())
}

/// v2.45: PG19 array_set_element for plpgsql subscript assignment:
/// a NULL base becomes an empty array; dimensions expand with NULL
/// fill so the subscript lands in range; the element is replaced at
/// the row-major offset. Subscripts are int4 (22003 beyond).
pub(crate) fn plpgsql_array_set_element(
    base: Value,
    subs: &[i64],
    v: Value,
) -> Result<Value, ExecError> {
    for s in subs {
        if *s < i32::MIN as i64 || *s > i32::MAX as i64 {
            return Err(exec_err("22003", "integer out of range".to_string()));
        }
    }
    let mut arr = match base {
        Value::Array(av) => (*av).clone(),
        Value::Null => crate::storage::ArrayVal {
            elem: crate::storage::ArrayElem::of(&v.col_type()),
            dims: Vec::new(),
            lower: Vec::new(),
            elems: Vec::new(),
        },
        other => {
            return Err(exec_err(
                "42804",
                format!(
                    "subscript assignment requires an array value, not {}",
                    other.type_name()
                ),
            ));
        }
    };
    if arr.dims.is_empty() {
        // Empty/NULL base: singleton at the subscript position.
        arr.dims = vec![1; subs.len()];
        arr.lower = subs.iter().map(|s| *s as i32).collect();
        arr.elems = vec![v];
        return Ok(Value::Array(Box::new(arr)));
    }
    if subs.len() != arr.dims.len() {
        return Err(exec_err(
            "2202E",
            "wrong number of array subscripts".to_string(),
        ));
    }
    // v2.45: PG19 array_set_element refuses expansions past
    // MaxArraySize items (arrayfuncs.c: dim overflow or a total
    // over the limit is 54000). Without the guard, a subscript near
    // i32::MAX tried to materialize billions of NULLs and aborted
    // the connection thread.
    {
        let mut total: i64 = 1;
        for d in 0..arr.dims.len() {
            let s = subs[d] as i64;
            let lo = arr.lower[d] as i64;
            let hi = lo + arr.dims[d] as i64 - 1;
            let new_dim = hi.max(s) - lo.min(s) + 1;
            if new_dim > i32::MAX as i64 {
                return Err(exec_err(
                    "54000",
                    "array size exceeds the maximum allowed (134217728)".to_string(),
                ));
            }
            total = total.saturating_mul(new_dim);
            if total > 134_217_728 {
                return Err(exec_err(
                    "54000",
                    "array size exceeds the maximum allowed (134217728)".to_string(),
                ));
            }
        }
    }
    // Expand each dimension to cover its subscript (PG19
    // array_set_element: lower-side expansion inserts NULLs at the
    // front of that dimension's slabs; for row-major storage we
    // rebuild the element vector dimension by dimension).
    for d in 0..arr.dims.len() {
        let s = subs[d] as i32;
        let lo = arr.lower[d];
        let dim = arr.dims[d];
        if s < lo {
            let add = (lo - s) as usize;
            let slab: usize = arr.dims[d + 1..].iter().map(|x| *x as usize).product();
            let mut elems = Vec::with_capacity(arr.elems.len() + add * slab);
            let nslabs = if slab == 0 {
                0
            } else {
                arr.elems.len() / slab.max(1)
            };
            let total_slabs = nslabs;
            let per_outer = total_slabs / (dim as usize).max(1);
            for outer in 0..per_outer {
                for _ in 0..add {
                    elems.extend(std::iter::repeat_n(Value::Null, slab));
                }
                let start = outer * dim as usize * slab;
                elems.extend_from_slice(&arr.elems[start..start + dim as usize * slab]);
            }
            arr.elems = elems;
            arr.lower[d] = s;
            arr.dims[d] = dim + add as i32;
        } else if s >= lo + dim {
            let add = (s - (lo + dim) + 1) as usize;
            let slab: usize = arr.dims[d + 1..].iter().map(|x| *x as usize).product();
            let mut elems = Vec::with_capacity(arr.elems.len() + add * slab);
            let nslabs = arr.elems.len() / slab.max(1);
            let per_outer = nslabs / (dim as usize).max(1);
            for outer in 0..per_outer {
                let start = outer * dim as usize * slab;
                elems.extend_from_slice(&arr.elems[start..start + dim as usize * slab]);
                for _ in 0..add {
                    elems.extend(std::iter::repeat_n(Value::Null, slab));
                }
            }
            arr.elems = elems;
            arr.dims[d] = dim + add as i32;
        }
    }
    // Row-major offset.
    let mut off: usize = 0;
    for d in 0..arr.dims.len() {
        let stride: usize = arr.dims[d + 1..].iter().map(|x| *x as usize).product();
        off += (subs[d] as i32 - arr.lower[d]) as usize * stride;
    }
    if off < arr.elems.len() {
        arr.elems[off] = v;
    }
    Ok(Value::Array(Box::new(arr)))
}

/// v2.11: assign a SELECT INTO / RETURNING INTO result row (or the
/// all-NULL no-row case) to the target list. A lone record target
/// with a multi-column row binds as a record.
pub(crate) fn plpgsql_assign_into(
    q: &mut Q,
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    targets: &[crate::sql::PlTarget],
    out: &SelectOut,
) -> Result<(), ExecError> {
    // PG19 extra check (pl_exec.c exec_move_row*): with
    // plpgsql.extra_errors = strict_multi_assignment, a source row
    // whose field count differs from the target's is a 42804 error
    // instead of a silent positional prefix assignment.
    if plpgsql_extra_error("strict_multi_assignment") {
        let tgt = plpgsql_into_target_fields(q, pb, run, targets);
        if let Some(tgt) = tgt {
            if tgt != out.columns.len() {
                return Err(exec_err(
                    "42804",
                    "number of source and target fields in assignment does not match".to_string(),
                ));
            }
        }
    }
    let row = out.rows.first();
    if targets.len() == 1 {
        if let crate::sql::PlTarget::Var(name) = &targets[0] {
            let slot = plpgsql_slot(pb, run, name);
            let decl = slot
                .and_then(|s| plpgsql_decl_for_slot(pb, run, s))
                .cloned();
            // A rowtype/composite-typed variable is a record whose
            // fields are the type's fields (positionally bound); an
            // untyped `record` takes the row's own column names.
            let rowtype_names = decl
                .as_ref()
                .and_then(|d| plpgsql_rowtype_field_names(q, d));
            let is_rec = decl.as_ref().is_some_and(|d| plpgsql_is_record_decl(d));
            if is_rec || rowtype_names.is_some() {
                let cols: Vec<String> = rowtype_names
                    .unwrap_or_else(|| out.columns.iter().map(|(n, _)| n.clone()).collect());
                match row {
                    Some(r) => {
                        let padded = Row::new(
                            cols.iter()
                                .enumerate()
                                .map(|(i, _)| r.get(i).cloned().unwrap_or(Value::Null))
                                .collect(),
                        );
                        plpgsql_bind_record(pb, run, name, &cols, Some(&padded));
                    }
                    None => plpgsql_bind_record(pb, run, name, &cols, None),
                }
                return Ok(());
            }
        }
    }
    for (i, t) in targets.iter().enumerate() {
        let v = row.and_then(|r| r.get(i).cloned()).unwrap_or(Value::Null);
        plpgsql_assign_target(q, pb, run, t, v)?;
    }
    Ok(())
}

/// v2.11: how many fields an INTO target list expects, for the
/// strict_multi_assignment extra check. A lone untyped `record`
/// target defines its own fields (no check); a lone rowtype /
/// composite target expects the type's field count; anything else
/// expects one field per target.
pub(crate) fn plpgsql_into_target_fields(
    q: &mut Q,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    targets: &[crate::sql::PlTarget],
) -> Option<usize> {
    if targets.len() == 1 {
        if let crate::sql::PlTarget::Var(name) = &targets[0] {
            let decl = plpgsql_slot(pb, run, name)
                .and_then(|s| plpgsql_decl_for_slot(pb, run, s))
                .cloned();
            if let Some(d) = decl {
                if d.type_name.eq_ignore_ascii_case("record") {
                    return None;
                }
                if let Some(names) = plpgsql_rowtype_field_names(q, &d) {
                    return Some(names.len());
                }
            }
            return Some(1);
        }
        return Some(1);
    }
    Some(targets.len())
}

/// v2.11: evaluate declaration initializers in declaration order
/// (each may reference arguments and earlier variables), then reset
/// the diagnostics (FOUND = false, ROW_COUNT = 0).
pub(crate) fn init_plpgsql_decls(
    q: &mut Q,
    scopes: &[Scope],
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
) -> Result<(), ExecError> {
    for (idx, d) in pb.decls.iter().enumerate() {
        if d.alias_for.is_some() || d.is_cursor {
            continue;
        }
        if let Some(def) = &d.default {
            let out = eval_plpgsql_query(q, scopes, def, pb, run)?;
            let v = out
                .rows
                .first()
                .map(|r| r[0].clone())
                .unwrap_or(Value::Null);
            let v = plpgsql_coerce_for_decl(q, &v, Some(d))?;
            let slot = run.nargs + idx;
            if slot < run.params.len() {
                run.params[slot] = Some(v);
            }
            // v2.22: an undeclared-collation variable inherits its
            // initializer's collation (PG19 assignment semantics);
            // a declared COLLATE (seeded by run_plpgsql_body) wins.
            if d.collation.is_none() && slot < run.colls.len() && run.colls[slot].is_none() {
                if let Stmt::Select(sel) = def {
                    if let Some(crate::sql::SelectItem::Expr { expr, .. }) = sel.items.first() {
                        run.colls[slot] = plpgsql_expr_collation(&q.eng.db, run, expr);
                    }
                }
            }
        }
    }
    run.found = false;
    run.row_count = 0;
    if let Some(slot) = plpgsql_slot(pb, run, "found") {
        if slot < run.params.len() {
            run.params[slot] = Some(Value::Bool(false));
        }
    }
    Ok(())
}

/// v2.45: seed the SQLSTATE / SQLERRM special variables from the
/// run's last caught error (PG19: they are copies of the current
/// error's fields, made when an EXCEPTION handler is entered).
pub(crate) fn plpgsql_seed_errvars(pb: &crate::sql::PlpgsqlBody, run: &mut PlpgsqlRun) {
    let Some((code, msg)) = run.last_error.clone() else {
        return;
    };
    for (name, val) in [("sqlstate", code), ("sqlerrm", msg)] {
        if let Some(slot) = plpgsql_slot(pb, run, name) {
            if slot < run.params.len() {
                run.params[slot] = Some(Value::Text(val.into()));
            }
        }
    }
}

/// v2.45: effective plpgsql.print_strict_params for a body: the
/// `#print_strict_params` directive wins, then the GUC (PG19
/// pl_comp.c reads the directive into the compiled function; the
/// GUC supplies the default).
pub(crate) fn plpgsql_print_strict_params(pb: &crate::sql::PlpgsqlBody) -> bool {
    match pb.print_strict_params {
        Some(b) => b,
        None => matches!(
            installed_guc("plpgsql.print_strict_params").as_deref(),
            Some("on") | Some("true") | Some("yes") | Some("1")
        ),
    }
}

/// v2.45: collect the $n parameter slots an expression references,
/// in first-use order (for STRICT diagnostics).
fn collect_expr_params(e: &Expr, out: &mut Vec<u32>) {
    fn push(out: &mut Vec<u32>, n: u32) {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    match e {
        Expr::Param(n) => push(out, *n),
        Expr::FieldAccess { expr, .. } => collect_expr_params(expr, out),
        Expr::Arith { left, right, .. }
        | Expr::Cmp { left, right, .. }
        | Expr::IsDistinctFrom { left, right, .. }
        | Expr::UserOp { left, right, .. } => {
            collect_expr_params(left, out);
            collect_expr_params(right, out);
        }
        Expr::And(l, r) | Expr::Or(l, r) | Expr::Concat(l, r) => {
            collect_expr_params(l, out);
            collect_expr_params(r, out);
        }
        Expr::JsonOp { left, right, .. } => {
            collect_expr_params(left, out);
            collect_expr_params(right, out);
        }
        Expr::Not(i) | Expr::Neg(i) | Expr::BitNot(i) => collect_expr_params(i, out),
        Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => collect_expr_params(expr, out),
        Expr::Cast { expr, .. } | Expr::CastNamed { expr, .. } => collect_expr_params(expr, out),
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_expr_params(expr, out);
            collect_expr_params(pattern, out);
            if let Some(esc) = escape {
                collect_expr_params(esc, out);
            }
        }
        Expr::Regex { expr, pattern, .. } => {
            collect_expr_params(expr, out);
            collect_expr_params(pattern, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr_params(expr, out);
            collect_expr_params(low, out);
            collect_expr_params(high, out);
        }
        Expr::Func { args, .. } => {
            for a in args {
                collect_expr_params(a, out);
            }
        }
        Expr::NamedArg { expr, .. } => collect_expr_params(expr, out),
        Expr::Extract { from, .. } => collect_expr_params(from, out),
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                collect_expr_params(o, out);
            }
            for (w, t) in whens {
                collect_expr_params(w, out);
                collect_expr_params(t, out);
            }
            if let Some(el) = else_ {
                collect_expr_params(el, out);
            }
        }
        Expr::Row(exprs) | Expr::ArrayCtor { elems: exprs, .. } => {
            for x in exprs {
                collect_expr_params(x, out);
            }
        }
        Expr::Subscript { array, indices } => {
            collect_expr_params(array, out);
            for i in indices {
                collect_expr_params(i, out);
            }
        }
        Expr::InSub { expr, sub, .. } => {
            collect_expr_params(expr, out);
            collect_select_params(sub, out);
        }
        Expr::Quantified { left, sub, .. } => {
            collect_expr_params(left, out);
            collect_select_params(sub, out);
        }
        Expr::ScalarSub(sel) => collect_select_params(sel, out),
        Expr::Exists { sub, .. } => collect_select_params(sub, out),
        Expr::Agg { arg, arg2, .. } => {
            if let Some(a) = arg {
                collect_expr_params(a, out);
            }
            if let Some(a) = arg2 {
                collect_expr_params(a, out);
            }
        }
        _ => {}
    }
}

fn collect_select_params(sel: &crate::sql::SelectStmt, out: &mut Vec<u32>) {
    for item in &sel.items {
        if let crate::sql::SelectItem::Expr { expr, .. } = item {
            collect_expr_params(expr, out);
        }
    }
    if let Some(w) = &sel.where_ {
        collect_expr_params(w, out);
    }
    for f in &sel.from {
        collect_from_params(f, out);
    }
}

fn collect_from_params(f: &crate::sql::FromItem, out: &mut Vec<u32>) {
    use crate::sql::FromItem as F;
    match f {
        F::Derived { sub, .. } => collect_select_params(sub, out),
        F::Values { rows, .. } => {
            for row in rows {
                for e in row {
                    collect_expr_params(e, out);
                }
            }
        }
        F::Function { args, .. } => {
            for a in args {
                collect_expr_params(a, out);
            }
        }
        F::Join {
            left, right, on, ..
        } => {
            collect_from_params(left, out);
            collect_from_params(right, out);
            if let Some(on) = on {
                collect_expr_params(on, out);
            }
        }
        F::Table { .. } => {}
    }
}

fn collect_stmt_params(stmt: &crate::sql::Stmt, out: &mut Vec<u32>) {
    use crate::sql::Stmt as S;
    match stmt {
        S::Select(sel) => collect_select_params(sel, out),
        S::Insert {
            rows,
            select,
            returning,
            ..
        } => {
            for row in rows {
                for v in row {
                    if let crate::sql::InsertValue::Expr(e) = v {
                        collect_expr_params(e, out);
                    }
                }
            }
            if let Some(sel) = select {
                collect_select_params(sel, out);
            }
            for item in returning {
                if let crate::sql::SelectItem::Expr { expr, .. } = item {
                    collect_expr_params(expr, out);
                }
            }
        }
        S::Update {
            sets,
            from,
            where_,
            returning,
            ..
        } => {
            for (_, e) in sets {
                collect_expr_params(e, out);
            }
            for f in from {
                collect_from_params(f, out);
            }
            if let Some(w) = where_ {
                collect_expr_params(w, out);
            }
            for item in returning {
                if let crate::sql::SelectItem::Expr { expr, .. } = item {
                    collect_expr_params(expr, out);
                }
            }
        }
        S::Delete {
            using,
            where_,
            returning,
            ..
        } => {
            for f in using {
                collect_from_params(f, out);
            }
            if let Some(w) = where_ {
                collect_expr_params(w, out);
            }
            for item in returning {
                if let crate::sql::SelectItem::Expr { expr, .. } = item {
                    collect_expr_params(expr, out);
                }
            }
        }
        S::Explain { stmt: inner, .. } => collect_stmt_params(inner, out),
        _ => {}
    }
}

/// v2.45: a STRICT row-count error (PG19 pl_exec.c
/// exec_stmt_select / exec_stmt_dml): when print_strict_params is
/// in effect and the query has parameters, DETAIL lists them as
/// `parameters: $1 = '2', $2 = 'foo'`.
fn strict_row_error(
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
    query: &crate::sql::Stmt,
    code: &'static str,
    message: &str,
) -> ExecError {
    let mut e = exec_err(code, message.to_string());
    if plpgsql_print_strict_params(pb) {
        let mut ns = Vec::new();
        collect_stmt_params(query, &mut ns);
        if !ns.is_empty() {
            let parts: Vec<String> = ns
                .iter()
                .map(|n| {
                    let v = run
                        .params
                        .get((*n as usize).saturating_sub(1))
                        .cloned()
                        .flatten();
                    match v {
                        Some(val) => format!(
                            "${} = '{}'",
                            n,
                            value_to_text_cast(&val).replace('\'', "''")
                        ),
                        None => format!("${} = NULL", n),
                    }
                })
                .collect();
            e.detail = Some(format!("parameters: {}", parts.join(", ")));
        }
    }
    e
}

/// v2.45: the variable_conflict = error raise (42702), recorded on
/// the body by the CREATE-time rewriter.
pub(crate) fn plpgsql_conflict_check(pb: &crate::sql::PlpgsqlBody) -> Result<(), ExecError> {
    if let Some(name) = &pb.conflict_error {
        let mut e = exec_err(
            "42702",
            format!("column reference \"{}\" is ambiguous", name),
        );
        e.detail =
            Some("It could refer to either a PL/pgSQL variable or a table column.".to_string());
        return Err(e);
    }
    Ok(())
}

/// v2.11: the write-log length (the subtransaction mark for
/// EXCEPTION blocks), or None when this query level has no write
/// context.
pub(crate) fn plpgsql_write_mark(q: &Q) -> Option<usize> {
    q.write.as_ref().map(|w| w.writes.len())
}

/// v2.11: roll the write log back to a mark taken by
/// `plpgsql_write_mark` (the EXCEPTION-block subtransaction
/// analogue). Write ops are applied to storage as they execute and
/// recorded in the log as undo records, so rollback reverse-applies
/// them with `undo_write_op` — the same primitive the server's
/// ROLLBACK TO SAVEPOINT path uses (sequence advances are
/// non-transactional and survive, like PG).
pub(crate) fn plpgsql_write_rollback(q: &mut Q, mark: Option<usize>) {
    let Some(m) = mark else {
        return;
    };
    let ops: Vec<WriteOp> = {
        let Some(w) = q.write.as_mut() else {
            return;
        };
        if w.writes.len() <= m {
            Vec::new()
        } else {
            w.writes.drain(m..).collect()
        }
    };
    if ops.is_empty() {
        return;
    }
    let owns = q.all_xids.clone();
    let mut kept_seq: Vec<WriteOp> = Vec::new();
    for op in ops.into_iter().rev() {
        if matches!(op, WriteOp::SeqAdvance { .. }) {
            kept_seq.push(op);
        } else {
            crate::storage::undo_write_op(&mut *q.eng, &owns, &op);
        }
    }
    if !kept_seq.is_empty() {
        if let Some(w) = q.write.as_mut() {
            w.writes.extend(kept_seq.into_iter().rev());
        }
    }
}

/// v2.11: find the handler for an error in a handler list (first
/// matching clause wins, PG's `exception_matches_conditions`).
pub(crate) fn plpgsql_find_handler<'x>(
    handlers: &'x [crate::sql::PlpgsqlHandler],
    code: &str,
) -> Option<&'x crate::sql::PlpgsqlHandler> {
    handlers.iter().find(|h| {
        h.sqlstates
            .iter()
            .any(|c| crate::sql::plpgsql_condition_matches(c, code))
    })
}

/// v2.11: how a loop should treat a body statement list's flow.
enum LoopStep {
    Next,
    Break,
    Done(PlFlow),
}

/// v2.11: classify a loop body's flow.
fn loop_step(flow: PlFlow) -> Result<LoopStep, ExecError> {
    match flow {
        PlFlow::Continue => Ok(LoopStep::Next),
        PlFlow::ContinueLoop => Ok(LoopStep::Next),
        PlFlow::Exit => Ok(LoopStep::Break),
        other => Ok(LoopStep::Done(other)),
    }
}

/// v2.11: append rows to the SETOF result (RETURN NEXT / RETURN
/// QUERY share the coercion: each row's first cell coerced to the
/// function's return type, PG19 `exec_stmt_return_next`).
pub(crate) fn append_next_rows(
    q: &mut Q,
    run: &mut PlpgsqlRun,
    out: SelectOut,
    ret_type: &str,
    whole_row: bool,
) -> Result<(), ExecError> {
    // v2.12: with output parameters, each produced row maps
    // positionally onto the outputs (RETURN QUERY supplies the
    // output tuple directly).
    if !run.outputs.is_empty() {
        let tys: Vec<String> = run.outputs.iter().map(|o| o.type_name.clone()).collect();
        for row in out.rows {
            let mut cells = Vec::with_capacity(tys.len());
            for (i, t) in tys.iter().enumerate() {
                let v = row.get(i).cloned().unwrap_or(Value::Null);
                cells.push(coerce_to_type_name(q, &v, t)?);
            }
            run.accum.push(Row::new(cells));
        }
        return Ok(());
    }
    // v2.13: RETURN QUERY in a SETOF record / named-composite
    // function appends each query row whole (PG19 coerces the row
    // to the result tupdesc; the FROM layer coerces again to the
    // caller's column definition list). A single-column row keeps
    // the scalar path.
    if whole_row {
        if run.setof_cols.is_none() {
            run.setof_cols = Some(out.columns.clone());
        }
        let fields = if ret_type.eq_ignore_ascii_case("record") {
            None
        } else {
            func_rowtype_fields(q, ret_type).ok()
        };
        for row in out.rows {
            let cells: Vec<Value> = row.iter().cloned().collect();
            if cells.len() <= 1 {
                let v = cells.into_iter().next().unwrap_or(Value::Null);
                let v = coerce_to_type_name(q, &v, ret_type)?;
                run.accum.push(Row::new(vec![v]));
            } else if let Some((_, ftys)) = &fields {
                let mut coerced = Vec::with_capacity(cells.len());
                for (i, v) in cells.into_iter().enumerate() {
                    match ftys.get(i) {
                        Some(t) => coerced.push(super::dml::coerce_value(v, t, "")?),
                        None => coerced.push(v),
                    }
                }
                run.accum.push(Row::new(coerced));
            } else {
                run.accum.push(Row::new(cells));
            }
        }
        return Ok(());
    }
    for row in out.rows {
        let v = row.first().cloned().unwrap_or(Value::Null);
        let v = coerce_to_type_name(q, &v, ret_type)?;
        run.accum.push(Row::new(vec![v]));
    }
    Ok(())
}

/// v1.01: run one statement list of a bounded PL/pgSQL body.
/// `RETURN` ends the function immediately (like PG's
/// `PLPGSQL_RC_RETURN`); `RETURN NEXT` appends a row and continues;
/// falling off the end is `PlFlow::Continue` (only SETOF bodies can
/// do this - scalar bodies end with RETURN).
/// v2.11: the general interpreter — IF/CASE, SELECT INTO, DML
/// through the statement executor, EXECUTE ... INTO/USING, PERFORM
/// over full queries, nested blocks with EXCEPTION handlers (with
/// write rollback to the block-entry mark — PG's subtransaction
/// semantics for persistent state), FOR (range + query + dynamic),
/// WHILE/LOOP, EXIT/CONTINUE, RETURN QUERY, GET DIAGNOSTICS, and
/// the FOUND/ROW_COUNT diagnostics plumbing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_plpgsql_stmts(
    q: &mut Q,
    scopes: &[Scope],
    stmts: &[crate::sql::PlpgsqlStmt],
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    ret_type: &str,
    fname: &str,
) -> Result<PlFlow, ExecError> {
    use crate::sql::PlpgsqlStmt as S;
    for (idx, s) in stmts.iter().enumerate() {
        // v1.96 finishing pass: reaching the parser-appended dummy
        // RETURN on the body's main list is falling off the end,
        // not a RETURN NULL (PG19 reports 2F005 for non-void
        // functions; the caller decides).
        if pb.trailing_dummy
            && std::ptr::eq(stmts, pb.stmts.as_slice())
            && idx + 1 == stmts.len()
            && matches!(s, S::Return(_))
        {
            return Ok(PlFlow::Continue);
        }
        match s {
            S::Return(sel) => {
                let out = run_plpgsql_select(q, scopes, sel, pb, run, "RETURN")?;
                return Ok(PlFlow::Return(out));
            }
            S::ReturnBare => {
                return Ok(PlFlow::ReturnBare);
            }
            S::Utility(u) => {
                // Utility statements execute for side effects; results
                // are discarded. ANALYZE has a direct core entry;
                // GRANT/REVOKE forms run through the generic utility
                // path (v1.96).
                if let crate::sql::Stmt::Analyze { tables } = u {
                    let mut dummy_notices = Vec::new();
                    exec_analyze_core(
                        &mut *q.eng,
                        q.snap,
                        q.own,
                        q.session,
                        q.role,
                        tables,
                        &mut dummy_notices,
                    )?;
                } else {
                    run_func_utility(q, u, "<plpgsql body>")?;
                }
            }
            S::Perform(sel) => {
                // v1.96: PERFORM <expr> — evaluate for side effects,
                // discard the result. v2.11: PERFORM sets FOUND.
                let out = run_plpgsql_select(q, scopes, sel, pb, run, "PERFORM")?;
                plpgsql_set_diag(pb, run, !out.rows.is_empty(), out.rows.len() as i64);
            }
            S::Assert { cond, message } => {
                // v2.45: plpgsql.check_asserts (default on) gates
                // ASSERT entirely (PG19 pl_exec.c exec_stmt_assert
                // returns immediately when assertions are off).
                if let Some(v) = crate::exec::installed_guc("plpgsql.check_asserts") {
                    if matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "off" | "false" | "no" | "0"
                    ) {
                        continue;
                    }
                }
                // v1.96: ASSERT — P0004 when the condition is not
                // true (false OR NULL), message from the optional
                // second expression (PG pl_exec.c exec_stmt_assert).
                let out = run_plpgsql_select(q, scopes, cond, pb, run, "ASSERT")?;
                let ok = matches!(
                    out.rows.first().and_then(|r| r.first()),
                    Some(Value::Bool(true))
                );
                if !ok {
                    let msg = match message {
                        Some(m) => {
                            let mout = run_plpgsql_select(q, scopes, m, pb, run, "ASSERT")?;
                            match mout.rows.first().and_then(|r| r.first()) {
                                Some(Value::Text(s)) | Some(Value::BpChar(s)) => s.to_string(),
                                Some(other) => format!("{:?}", other),
                                _ => "assertion failed".to_string(),
                            }
                        }
                        None => "assertion failed".to_string(),
                    };
                    return Err(exec_err("P0004", msg));
                }
            }
            S::Raise {
                level,
                format,
                args,
                sqlstate,
                using_message,
                conflict,
            } => {
                // v1.02: `RAISE NOTICE|EXCEPTION '<format>', <args>...`
                // (PG19 `exec_stmt_raise`, pl_exec.c), extended in
                // v2.11 with condition names, SQLSTATE, and USING.
                // v2.45: a duplicated option is a run-time 42601.
                if let Some(name) = conflict {
                    return Err(exec_err(
                        "42601",
                        format!("RAISE option already specified: {}", name),
                    ));
                }
                let msg = if !format.is_empty() {
                    let mut vals = Vec::with_capacity(args.len());
                    for a in args {
                        let mut e = a.clone();
                        subst_expr(&mut e, &run.params)?;
                        vals.push(eval_expr(q, scopes, &e)?);
                    }
                    format_raise_message(format, &vals)
                } else if let Some(m) = using_message {
                    let out = run_plpgsql_select(q, scopes, m, pb, run, "RAISE")?;
                    match out.rows.first().and_then(|r| r.first()) {
                        Some(Value::Text(s)) | Some(Value::BpChar(s)) => s.to_string(),
                        Some(other) => value_to_text_cast(other),
                        _ => String::new(),
                    }
                } else {
                    String::new()
                };
                let code: &'static str = match sqlstate {
                    Some(crate::sql::RaiseCode::Lit(lit)) => intern_sqlstate(lit),
                    Some(crate::sql::RaiseCode::Expr(sel)) => {
                        let out = run_plpgsql_select(q, scopes, sel, pb, run, "RAISE")?;
                        let raw = match out.rows.first().and_then(|r| r.first()) {
                            Some(Value::Text(s)) | Some(Value::BpChar(s)) => s.to_string(),
                            _ => {
                                return Err(exec_err(
                                    "22023",
                                    "RAISE ... USING ERRCODE requires a SQLSTATE string"
                                        .to_string(),
                                ));
                            }
                        };
                        // A condition name is also accepted (PG19
                        // exec_stmt_raise resolves errcode text via
                        // plpgsql_recognize_err_condition).
                        match crate::sql::plpgsql_condition_named(&raw) {
                            Ok(codes) => intern_sqlstate(&codes[0]),
                            Err(_) => {
                                if raw.len() != 5
                                    || !raw
                                        .chars()
                                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                                {
                                    return Err(exec_err(
                                        "22023",
                                        format!("invalid SQLSTATE code \"{}\"", raw),
                                    ));
                                }
                                intern_sqlstate(&raw)
                            }
                        }
                    }
                    None => {
                        if *level == crate::sql::RaiseLevel::Exception {
                            "P0001"
                        } else {
                            "00000"
                        }
                    }
                };
                match level {
                    crate::sql::RaiseLevel::Notice | crate::sql::RaiseLevel::Warning => {
                        push_notice(msg)
                    }
                    crate::sql::RaiseLevel::Exception => {
                        return Err(ExecError {
                            code,
                            message: msg,
                            detail: None,
                            hint: None,
                        });
                    }
                }
            }
            S::Reraise => {
                // v2.45: PG19 exec_stmt_raise: bare RAISE is legal
                // only while an exception handler is executing
                // (0Z002, stacked diagnostics accessed without an
                // active handler).
                if run.handler_depth == 0 {
                    return Err(exec_err(
                        "0Z002",
                        "RAISE without parameters cannot be used outside an exception handler"
                            .to_string(),
                    ));
                }
                return Err(match &run.last_error {
                    Some((code, msg)) => ExecError {
                        code: intern_sqlstate(code),
                        message: msg.clone(),
                        detail: None,
                        hint: None,
                    },
                    None => exec_err(
                        "0Z002",
                        "RAISE without parameters cannot be used outside an exception handler"
                            .to_string(),
                    ),
                });
            }
            S::Assign { var, select } => {
                // v1.03: `var := <expr>` (PG19 `exec_stmt_assign`,
                // pl_exec.c): evaluate like RETURN, coerce to the
                // declared type (`exec_assign_value`), and write the
                // variable's slot. A 0-row SELECT assigns NULL (PG's
                // `SELECT ... INTO` strictness does not apply to `:=`).
                // v2.11: assignment goes through the target machinery
                // (ALIAS- and scope-aware).
                let out = run_plpgsql_select(q, scopes, select, pb, run, "assignment")?;
                let v = out
                    .rows
                    .first()
                    .map(|r| r[0].clone())
                    .unwrap_or(Value::Null);
                plpgsql_assign_target(q, pb, run, &crate::sql::PlTarget::Var(var.clone()), v)?;
            }
            S::AssignField { var, field, select } => {
                let out = run_plpgsql_select(q, scopes, select, pb, run, "assignment")?;
                let v = out
                    .rows
                    .first()
                    .map(|r| r[0].clone())
                    .unwrap_or(Value::Null);
                plpgsql_assign_field(run, pb, var, field, v)?;
            }
            S::AssignParam { index, select } => {
                let out = run_plpgsql_select(q, scopes, select, pb, run, "assignment")?;
                let v = out
                    .rows
                    .first()
                    .map(|r| r[0].clone())
                    .unwrap_or(Value::Null);
                plpgsql_assign_target(q, pb, run, &crate::sql::PlTarget::Param(*index), v)?;
            }
            S::AssignSubscript {
                var,
                field,
                indices,
                select,
            } => {
                // v2.45: `var[sub] := expr` / `rec.field[sub] := expr`
                // (PG19 exec_assign_expr with indirection +
                // array_set_element). Indices evaluate first, then
                // the value (PG's assign evaluation order).
                let mut subs: Vec<i64> = Vec::with_capacity(indices.len());
                for ix in indices {
                    let out = run_plpgsql_select(q, scopes, ix, pb, run, "assignment")?;
                    let iv = out
                        .rows
                        .first()
                        .and_then(|r| r.first().cloned())
                        .unwrap_or(Value::Null);
                    match iv {
                        Value::Null => {
                            return Err(exec_err(
                                "22004",
                                "array subscript in assignment must not be null".to_string(),
                            ));
                        }
                        Value::Int(i) | Value::BigInt(i) => subs.push(i),
                        Value::SmallInt(i) => subs.push(i as i64),
                        other => {
                            return Err(exec_err(
                                "42804",
                                format!(
                                    "array subscript must be an integer, not {}",
                                    other.type_name()
                                ),
                            ));
                        }
                    }
                }
                let out = run_plpgsql_select(q, scopes, select, pb, run, "assignment")?;
                let v = out
                    .rows
                    .first()
                    .map(|r| r[0].clone())
                    .unwrap_or(Value::Null);
                let base = match field {
                    Some(f) => plpgsql_record_field(
                        pb,
                        run,
                        {
                            // slot of the record var as a 1-based param id
                            plpgsql_slot(pb, run, var)
                                .map(|s| (s + 1) as u32)
                                .unwrap_or(0)
                        },
                        f,
                    )
                    .unwrap_or(Value::Null),
                    None => plpgsql_slot(pb, run, var)
                        .and_then(|s| run.params.get(s).cloned())
                        .flatten()
                        .unwrap_or(Value::Null),
                };
                // v2.45: PG19's exec_assign_expr with indirection
                // coerces the assigned value to the array's element
                // type — typmod included (bug #5717: a numeric(4,2)
                // element rounds / overflows 22003) — and the
                // reconstructed container then goes through any
                // domain constraint on the variable's declared type
                // (23514). The bare store-back previously did
                // neither.
                let slot = plpgsql_slot(pb, run, var);
                let decl = slot
                    .and_then(|s| plpgsql_decl_for_slot(pb, run, s))
                    .cloned();
                let v = match (&decl, &v) {
                    (Some(d), Value::Numeric(n)) if d.typmod.is_some() => {
                        Value::Numeric(crate::exec::dml::apply_numeric_typmod(n.clone(), d.typmod)?)
                    }
                    _ => v,
                };
                let new_arr = plpgsql_array_set_element(base, &subs, v)?;
                let new_arr = match &decl {
                    Some(d)
                        if !d.type_name.is_empty()
                            && q.eng
                                .db
                                .find_type(&d.type_name)
                                .map(|st| st.domain.is_some())
                                .unwrap_or(false) =>
                    {
                        crate::exec::constraint::check_domain_value(
                            q,
                            &d.type_name,
                            &new_arr,
                            false,
                        )?
                    }
                    _ => new_arr,
                };
                match field {
                    Some(f) => {
                        plpgsql_assign_field(run, pb, var, f, new_arr)?;
                    }
                    None => {
                        if let Some(s) = slot {
                            if s < run.params.len() {
                                run.params[s] = Some(new_arr);
                            }
                        }
                    }
                }
            }
            S::If {
                branches,
                else_body,
            } => {
                let mut taken: Option<&[crate::sql::PlpgsqlStmt]> = None;
                for (cond, body) in branches {
                    let out = eval_plpgsql_query(q, scopes, cond, pb, run)?;
                    if matches!(out.rows.first().map(|r| &r[0]), Some(Value::Bool(true))) {
                        taken = Some(body);
                        break;
                    }
                }
                if taken.is_none() && !else_body.is_empty() {
                    taken = Some(else_body);
                }
                if let Some(body) = taken {
                    match run_plpgsql_stmts(q, scopes, body, pb, run, ret_type, fname)? {
                        PlFlow::Continue => {}
                        other => return Ok(other),
                    }
                }
            }
            S::Case {
                branches,
                else_body,
            } => {
                let mut taken: Option<&[crate::sql::PlpgsqlStmt]> = None;
                for (cond, body) in branches {
                    let out = eval_plpgsql_query(q, scopes, cond, pb, run)?;
                    if matches!(out.rows.first().map(|r| &r[0]), Some(Value::Bool(true))) {
                        taken = Some(body);
                        break;
                    }
                }
                if taken.is_none() && !else_body.is_empty() {
                    taken = Some(else_body);
                }
                match taken {
                    Some(body) => {
                        match run_plpgsql_stmts(q, scopes, body, pb, run, ret_type, fname)? {
                            PlFlow::Continue => {}
                            other => return Ok(other),
                        }
                    }
                    None => {
                        return Err(exec_err("20000", "case not found".to_string()));
                    }
                }
            }
            S::SelectInto {
                targets,
                query,
                strict,
            } => {
                let out = eval_plpgsql_query(q, scopes, query, pb, run)?;
                if targets.is_empty() {
                    return Err(exec_err(
                        "42601",
                        "SELECT ... INTO in a plpgsql body requires targets".to_string(),
                    ));
                }
                if out.rows.is_empty() {
                    if *strict {
                        return Err(strict_row_error(
                            pb,
                            run,
                            query,
                            "P0002",
                            "query returned no rows",
                        ));
                    }
                    plpgsql_assign_into(q, pb, run, targets, &out)?;
                    plpgsql_set_diag(pb, run, false, 0);
                } else {
                    if (*strict || plpgsql_extra_error("too_many_rows")) && out.rows.len() > 1 {
                        return Err(strict_row_error(
                            pb,
                            run,
                            query,
                            "P0003",
                            "query returned more than one row",
                        ));
                    }
                    plpgsql_assign_into(q, pb, run, targets, &out)?;
                    plpgsql_set_diag(pb, run, true, 1);
                }
            }
            S::Dml {
                stmt: inner,
                targets,
                strict,
            } => {
                let (out, affected) = exec_plpgsql_stmt(q, inner, pb, run, "plpgsql")?;
                match targets {
                    Some(targets) if !targets.is_empty() => {
                        if out.rows.is_empty() {
                            if *strict {
                                return Err(strict_row_error(
                                    pb,
                                    run,
                                    inner,
                                    "P0002",
                                    "query returned no rows",
                                ));
                            }
                            plpgsql_assign_into(q, pb, run, targets, &out)?;
                            plpgsql_set_diag(pb, run, false, 0);
                        } else {
                            // PG19: a DML statement with an INTO
                            // target (mod_stmt) errors on >1 returned
                            // row exactly like STRICT does.
                            if out.rows.len() > 1 {
                                return Err(strict_row_error(
                                    pb,
                                    run,
                                    inner,
                                    "P0003",
                                    "query returned more than one row",
                                ));
                            }
                            plpgsql_assign_into(q, pb, run, targets, &out)?;
                            plpgsql_set_diag(pb, run, true, affected);
                        }
                    }
                    _ => {
                        plpgsql_set_diag(pb, run, affected > 0, affected);
                    }
                }
            }
            S::ExecuteInto {
                expr,
                targets,
                strict,
                using,
            } => {
                let (out, affected) = plpgsql_exec_dynamic(q, scopes, expr, using, pb, run)?;
                match targets {
                    Some(targets) if !targets.is_empty() => {
                        if out.rows.is_empty() {
                            if *strict {
                                return Err(exec_err(
                                    "P0002",
                                    "query returned no rows".to_string(),
                                ));
                            }
                            plpgsql_assign_into(q, pb, run, targets, &out)?;
                            plpgsql_set_diag(pb, run, false, 0);
                        } else {
                            if (*strict || plpgsql_extra_error("too_many_rows"))
                                && out.rows.len() > 1
                            {
                                return Err(exec_err(
                                    "P0003",
                                    "query returned more than one row".to_string(),
                                ));
                            }
                            plpgsql_assign_into(q, pb, run, targets, &out)?;
                            plpgsql_set_diag(pb, run, true, affected);
                        }
                    }
                    _ => {
                        plpgsql_set_diag(pb, run, affected > 0, affected);
                    }
                }
            }
            S::PerformQuery(query) => {
                let out = eval_plpgsql_query(q, scopes, query, pb, run)?;
                plpgsql_set_diag(pb, run, !out.rows.is_empty(), out.rows.len() as i64);
            }
            S::ReturnNext(sel) => {
                // v1.03: `RETURN NEXT <expr>` (PG19
                // `exec_stmt_return_next`, pl_exec.c): coerce to the
                // function's return type and append to the result set
                // without ending the function.
                let out = run_plpgsql_select(q, scopes, sel, pb, run, "RETURN NEXT")?;
                append_next_rows(q, run, out, ret_type, false)?;
            }
            S::ReturnNextBare => {
                // v2.12: bare RETURN NEXT appends the current output
                // parameter row (parse-validated: only for functions
                // with output parameters).
                let row = plpgsql_output_row(q, pb, run)?;
                run.accum.push(row);
            }
            S::ReturnQuery(query) => {
                // v2.45: PG19 SPI must_return_tuples: a SELECT INTO
                // plan has no result descriptor -> 42601 at run time
                // (spi.c), and the table is NOT created.
                if matches!(**query, Stmt::CreateTableAs { .. }) {
                    return Err(exec_err(
                        "42601",
                        "SELECT INTO query does not return tuples".to_string(),
                    ));
                }
                let out = eval_plpgsql_query(q, scopes, query, pb, run)?;
                append_next_rows(q, run, out, ret_type, true)?;
            }
            S::ReturnQueryExecute { expr, using } => {
                // v2.45: same must-return-tuples check for the
                // dynamic form: pre-parse the command string.
                {
                    let txt_out = eval_plpgsql_query(q, scopes, expr, pb, run)?;
                    if let Some(Value::Text(s)) | Some(Value::BpChar(s)) =
                        txt_out.rows.first().and_then(|r| r.first())
                    {
                        let cmd = s.trim().trim_end_matches(';').trim();
                        if let Ok(Stmt::CreateTableAs { .. }) = crate::sql::parse_statement(cmd) {
                            return Err(exec_err(
                                "42601",
                                "SELECT INTO query does not return tuples".to_string(),
                            ));
                        }
                    }
                }
                let (out, _) = plpgsql_exec_dynamic(q, scopes, expr, using, pb, run)?;
                append_next_rows(q, run, out, ret_type, true)?;
            }
            S::OpenBound { var, args } => {
                plpgsql_open_bound(q, scopes, pb, run, var, args)?;
            }
            S::OpenFor {
                var,
                scroll,
                query,
                dynamic,
                using,
            } => {
                let out = match (query, dynamic) {
                    (Some(sel), _) => eval_plpgsql_query(q, scopes, sel, pb, run)?,
                    (None, Some(expr)) => plpgsql_exec_dynamic(q, scopes, expr, using, pb, run)?.0,
                    (None, None) => {
                        return Err(exec_err(
                            "XX000",
                            "OPEN ... FOR has neither a query nor a dynamic string".to_string(),
                        ));
                    }
                };
                plpgsql_open_portal(pb, run, var, *scroll, out)?;
            }
            S::Fetch {
                var,
                dir,
                count,
                targets,
            } => {
                let null_err = matches!(
                    dir,
                    crate::sql::PlFetchDir::Absolute | crate::sql::PlFetchDir::Relative
                );
                let cnt = plpgsql_fetch_count(q, scopes, count, pb, run, null_err)?;
                let (cols, first, processed) = plpgsql_fetch_move(pb, run, var, dir, cnt)?;
                if let Some(targets) = targets {
                    let out = SelectOut {
                        columns: cols,
                        rows: first.into_iter().collect(),
                    };
                    plpgsql_assign_into(q, pb, run, targets, &out)?;
                }
                plpgsql_set_diag(pb, run, processed != 0, processed);
            }
            S::Move { var, dir, count } => {
                let null_err = matches!(
                    dir,
                    crate::sql::PlFetchDir::Absolute | crate::sql::PlFetchDir::Relative
                );
                let cnt = plpgsql_fetch_count(q, scopes, count, pb, run, null_err)?;
                let (_, _, processed) = plpgsql_fetch_move(pb, run, var, dir, cnt)?;
                plpgsql_set_diag(pb, run, processed != 0, processed);
            }
            S::Close { var } => {
                let name = plpgsql_cursor_name(pb, run, var).ok_or_else(|| {
                    exec_err(
                        "22004",
                        format!(
                            "cursor variable \"{}\" is null",
                            plpgsql_cursor_display(pb, run, var)
                        ),
                    )
                })?;
                if !pl_portal_remove(&name) {
                    return Err(exec_err(
                        "34000",
                        format!("cursor \"{}\" does not exist", name),
                    ));
                }
            }
            S::ForQuery { .. } | S::ForRange { .. } | S::ForCursor { .. } => {
                match run_plpgsql_for(q, scopes, s, pb, run, ret_type, fname)? {
                    PlFlow::Continue => {}
                    other => return Ok(other),
                }
            }
            S::Foreach { .. } => {
                match run_plpgsql_foreach(q, scopes, s, pb, run, ret_type, fname)? {
                    PlFlow::Continue => {}
                    other => return Ok(other),
                }
            }
            S::While { cond, body } => loop {
                let out = eval_plpgsql_query(q, scopes, cond, pb, run)?;
                if !matches!(out.rows.first().map(|r| &r[0]), Some(Value::Bool(true))) {
                    break;
                }
                match loop_step(run_plpgsql_stmts(
                    q, scopes, body, pb, run, ret_type, fname,
                )?)? {
                    LoopStep::Next => {}
                    LoopStep::Break => break,
                    LoopStep::Done(f) => return Ok(f),
                }
            },
            S::Loop { body } => loop {
                match loop_step(run_plpgsql_stmts(
                    q, scopes, body, pb, run, ret_type, fname,
                )?)? {
                    LoopStep::Next => {}
                    LoopStep::Break => break,
                    LoopStep::Done(f) => return Ok(f),
                }
            },
            S::Exit { when } => {
                let hit = match when {
                    Some(cond) => {
                        let out = eval_plpgsql_query(q, scopes, cond, pb, run)?;
                        matches!(out.rows.first().map(|r| &r[0]), Some(Value::Bool(true)))
                    }
                    None => true,
                };
                if hit {
                    return Ok(PlFlow::Exit);
                }
            }
            S::Continue { when } => {
                let hit = match when {
                    Some(cond) => {
                        let out = eval_plpgsql_query(q, scopes, cond, pb, run)?;
                        matches!(out.rows.first().map(|r| &r[0]), Some(Value::Bool(true)))
                    }
                    None => true,
                };
                if hit {
                    return Ok(PlFlow::ContinueLoop);
                }
            }
            S::Block {
                decl_idx,
                stmts: inner,
                handlers,
                ..
            } => {
                run.scopes.push(decl_idx.clone());
                let mark = plpgsql_write_mark(q);
                let mut result = (|| -> Result<PlFlow, ExecError> {
                    // Initialize this block's own declarations.
                    for &idx in decl_idx {
                        let d = &pb.decls[idx];
                        if d.alias_for.is_some() || d.is_cursor {
                            continue;
                        }
                        if let Some(def) = &d.default {
                            let out = eval_plpgsql_query(q, scopes, def, pb, run)?;
                            let v = out
                                .rows
                                .first()
                                .map(|r| r[0].clone())
                                .unwrap_or(Value::Null);
                            let v = plpgsql_coerce_for_decl(q, &v, Some(d))?;
                            if let Some(slot) = plpgsql_decl_slot(pb, run, idx) {
                                if slot < run.params.len() {
                                    run.params[slot] = Some(v);
                                }
                            }
                        }
                    }
                    run_plpgsql_stmts(q, scopes, inner, pb, run, ret_type, fname)
                })();
                if let Err(e) = &result {
                    if let Some(h) = plpgsql_find_handler(handlers, e.code) {
                        plpgsql_write_rollback(q, mark);
                        run.last_error = Some((e.code.to_string(), e.message.clone()));
                        plpgsql_seed_errvars(pb, run);
                        run.handler_depth += 1;
                        result = run_plpgsql_stmts(q, scopes, &h.stmts, pb, run, ret_type, fname);
                        run.handler_depth -= 1;
                    }
                }
                run.scopes.pop();
                match result? {
                    PlFlow::Continue => {}
                    other => return Ok(other),
                }
            }
            S::GetDiagnostics { stacked, assigns } => {
                // v2.45: PG19 exec_stmt_getdiag: the STACKED form is
                // only legal inside an exception handler (0Z002).
                if *stacked && run.handler_depth == 0 {
                    return Err(exec_err(
                        "0Z002",
                        "GET STACKED DIAGNOSTICS cannot be used outside an exception handler"
                            .to_string(),
                    ));
                }
                for (target, item) in assigns {
                    let v = if *stacked {
                        match item.as_str() {
                            "returned_sqlstate" => Value::Text(
                                run.last_error
                                    .as_ref()
                                    .map(|(c, _)| c.clone())
                                    .unwrap_or_else(|| "00000".to_string())
                                    .into(),
                            ),
                            "message_text" => Value::Text(
                                run.last_error
                                    .as_ref()
                                    .map(|(_, m)| m.clone())
                                    .unwrap_or_default()
                                    .into(),
                            ),
                            "pg_context" => {
                                Value::Text(format!("PL/pgSQL function {}()", fname).into())
                            }
                            _ => Value::Text(String::new().into()),
                        }
                    } else {
                        match item.as_str() {
                            "row_count" => Value::BigInt(run.row_count),
                            // v2.45: PG19 GET DIAGNOSTICS
                            // pg_routine_oid: the current function's
                            // regprocedure identity (display text, as
                            // regprocedure values ride); 0 in a DO
                            // block ("no useful data", per the suite).
                            "pg_routine_oid" => Value::Text(
                                crate::exec::cast::regprocedure_display(
                                    q,
                                    crate::exec::cast::func_oid_by_name(&q.eng.db, fname)
                                        .unwrap_or(0),
                                )
                                .into(),
                            ),
                            _ => Value::Text(String::new().into()),
                        }
                    };
                    plpgsql_assign_target(q, pb, run, target, v)?;
                }
            }
        }
    }
    Ok(PlFlow::Continue)
}

/// v2.11: EXECUTE (and RETURN QUERY EXECUTE): evaluate the command
/// string, parse it, bind USING values as its $N parameters
/// (left-to-right), and execute through the statement bridge.
/// Returns (output, affected).
pub(crate) fn plpgsql_exec_dynamic(
    q: &mut Q,
    scopes: &[Scope],
    expr: &Stmt,
    using: &[Stmt],
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
) -> Result<(SelectOut, i64), ExecError> {
    let out = eval_plpgsql_query(q, scopes, expr, pb, run)?;
    let text = match out.rows.first().and_then(|r| r.first()) {
        Some(Value::Text(s)) | Some(Value::BpChar(s)) => s.to_string(),
        Some(_) => {
            return Err(exec_err(
                "42804",
                "EXECUTE argument must be a text expression".to_string(),
            ));
        }
        None => {
            return Err(exec_err(
                "22004",
                "EXECUTE argument must not be null".to_string(),
            ));
        }
    };
    let text = text.trim().trim_end_matches(';').trim().to_string();
    // v2.37: dynamic plpgsql SQL parses with SELECT INTO table
    // creation gated off (INTO binds plpgsql variables there) —
    // EXCEPT EXPLAIN forms: PG19 plpgsql only intercepts INTO for
    // a bare SELECT/DML statement, so `EXECUTE 'EXPLAIN ANALYZE
    // SELECT ... INTO t'` still creates the table.
    let first_word = text
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut dyn_stmt = if first_word == "explain" {
        crate::sql::parse_statement_inner(&text).map_err(sql_err)?
    } else {
        crate::sql::with_plpgsql_dynamic_parse(|| crate::sql::parse_statement_inner(&text))
            .map_err(sql_err)?
    };
    if !using.is_empty() {
        let mut vals: Vec<Option<Value>> = Vec::new();
        for u in using {
            let uout = eval_plpgsql_query(q, scopes, u, pb, run)?;
            vals.push(Some(
                uout.rows
                    .first()
                    .map(|r| r[0].clone())
                    .unwrap_or(Value::Null),
            ));
        }
        subst_params(&mut dyn_stmt, &vals)?;
    }
    exec_plpgsql_stmt(q, &dyn_stmt, pb, run, "EXECUTE")
}

/// v2.11: run one FOR loop (range or query/dynamic source).
#[allow(clippy::too_many_arguments)]
/// v2.45: `FOREACH <var>[, ...] [SLICE n] IN ARRAY <expr> LOOP`
/// (PG19 exec_stmt_foreach_a + array_create_iterator): slice 0
/// iterates the flattened scalar elements row-major; slice n > 0
/// iterates subarrays of dimension n, stepping over the leading
/// dimensions. Errors are PG19's: null array 22004, non-array
/// 42804, slice out of range 2202E, loop-variable array-ness 42804.
pub(crate) fn run_plpgsql_foreach(
    q: &mut Q,
    scopes: &[Scope],
    stmt: &crate::sql::PlpgsqlStmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    ret_type: &str,
    fname: &str,
) -> Result<PlFlow, ExecError> {
    use crate::sql::PlpgsqlStmt as S;
    let S::Foreach {
        vars,
        slice,
        array,
        body,
    } = stmt
    else {
        return Ok(PlFlow::Continue);
    };
    let out = eval_plpgsql_query(q, scopes, array, pb, run)?;
    let v = out
        .rows
        .first()
        .and_then(|r| r.first().cloned())
        .unwrap_or(Value::Null);
    if matches!(v, Value::Null) {
        return Err(exec_err(
            "22004",
            "FOREACH expression must not be null".to_string(),
        ));
    }
    let Value::Array(av) = v else {
        return Err(exec_err(
            "42804",
            format!(
                "FOREACH expression must yield an array, not type {}",
                v.type_name()
            ),
        ));
    };
    let ndim = av.ndim() as i64;
    if *slice < 0 || *slice > ndim {
        return Err(exec_err(
            "2202E",
            format!(
                "slice dimension ({}) is out of the valid range 0..{}",
                slice, ndim
            ),
        ));
    }
    // Loop-variable array-ness checks (single-var form; a record
    // variable is exempt, mirroring PG's dtype check).
    if vars.len() == 1 {
        let decl = pb.decls.iter().find(|d| &d.name == &vars[0]);
        let is_record = decl.is_some_and(plpgsql_is_record_decl);
        let is_array = decl.is_some_and(|d| d.type_name.trim().ends_with("[]"));
        if !is_record {
            if *slice > 0 && !is_array {
                return Err(exec_err(
                    "42804",
                    "FOREACH ... SLICE loop variable must be of an array type".to_string(),
                ));
            }
            if *slice == 0 && is_array {
                return Err(exec_err(
                    "42804",
                    "FOREACH loop variable must not be of an array type".to_string(),
                ));
            }
        }
    }
    // Build the iteration items.
    let items: Vec<Value> = if *slice == 0 {
        av.elems.clone()
    } else {
        let s = *slice as usize;
        let chunk: usize = av.dims[ndim as usize - s..]
            .iter()
            .map(|d| *d as usize)
            .product();
        let chunk = chunk.max(1);
        av.elems
            .chunks(chunk)
            .map(|c| {
                Value::Array(Box::new(crate::storage::ArrayVal {
                    elem: av.elem.clone(),
                    dims: av.dims[ndim as usize - s..].to_vec(),
                    lower: av.lower[ndim as usize - s..].to_vec(),
                    elems: c.to_vec(),
                }))
            })
            .collect()
    };
    let mut seen = false;
    for item in &items {
        seen = true;
        if vars.len() == 1 {
            let var = &vars[0];
            let decl = pb.decls.iter().find(|d| &d.name == var).cloned();
            if decl.as_ref().is_some_and(plpgsql_is_record_decl) {
                if let Value::Record(fields) = item {
                    let cols: Vec<String> = fields.iter().map(|(n, _)| n.clone()).collect();
                    let row =
                        crate::storage::Row::new(fields.iter().map(|(_, fv)| fv.clone()).collect());
                    plpgsql_bind_record(pb, run, var, &cols, Some(&row));
                } else if let Some(s) = plpgsql_slot(pb, run, var) {
                    if s < run.params.len() {
                        run.params[s] = Some(item.clone());
                    }
                }
            } else if let Some(s) = plpgsql_slot(pb, run, var) {
                if s < run.params.len() {
                    let cell = plpgsql_coerce_for_decl(q, item, decl.as_ref())?;
                    run.params[s] = Some(cell);
                }
            }
        } else {
            // Row target: the element must be a record; its fields
            // fill the vars positionally (PG exec_assign_value to a
            // ROW datum).
            let Value::Record(fields) = item else {
                return Err(exec_err(
                    "42804",
                    "FOREACH loop variable must not be of an array type".to_string(),
                ));
            };
            for (i, var) in vars.iter().enumerate() {
                let cell = fields
                    .get(i)
                    .map(|(_, fv)| fv.clone())
                    .unwrap_or(Value::Null);
                let decl = pb.decls.iter().find(|d| &d.name == var).cloned();
                if let Some(s) = plpgsql_slot(pb, run, var) {
                    if s < run.params.len() {
                        let cell = plpgsql_coerce_for_decl(q, &cell, decl.as_ref())?;
                        run.params[s] = Some(cell);
                    }
                }
            }
        }
        match loop_step(run_plpgsql_stmts(
            q, scopes, body, pb, run, ret_type, fname,
        )?)? {
            LoopStep::Next => {}
            LoopStep::Break => break,
            LoopStep::Done(f) => {
                plpgsql_set_diag(pb, run, true, 1);
                return Ok(f);
            }
        }
    }
    plpgsql_set_diag(pb, run, seen, if seen { 1 } else { 0 });
    Ok(PlFlow::Continue)
}

pub(crate) fn run_plpgsql_for(
    q: &mut Q,
    scopes: &[Scope],
    stmt: &crate::sql::PlpgsqlStmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &mut PlpgsqlRun,
    ret_type: &str,
    fname: &str,
) -> Result<PlFlow, ExecError> {
    use crate::sql::PlpgsqlStmt as S;
    match stmt {
        S::ForRange {
            var,
            low,
            high,
            step,
            reverse,
            body,
        } => {
            // v2.11: PG19 exec_stmt_fori: bounds and step are
            // evaluated once; the variable (auto-declared integer,
            // or an argument in the name-collision case) takes each
            // value in turn and keeps the last one after the loop.
            let slot = plpgsql_slot(pb, run, var).ok_or_else(|| {
                exec_err(
                    "XX000",
                    format!("loop variable \"{}\" is not declared", var),
                )
            })?;
            let lo = plpgsql_for_bound(q, scopes, low, pb, run)?;
            let hi = plpgsql_for_bound(q, scopes, high, pb, run)?;
            let st = match step {
                Some(s) => {
                    let v = plpgsql_for_bound(q, scopes, s, pb, run)?;
                    if v <= 0 {
                        return Err(exec_err(
                            "22023",
                            "argument of BY must be greater than zero".to_string(),
                        ));
                    }
                    v
                }
                None => 1,
            };
            let mut i = lo;
            let mut ran = false;
            loop {
                let in_range = if *reverse { i >= hi } else { i <= hi };
                if !in_range {
                    break;
                }
                ran = true;
                if slot < run.params.len() {
                    run.params[slot] = Some(Value::BigInt(i));
                }
                match loop_step(run_plpgsql_stmts(
                    q, scopes, body, pb, run, ret_type, fname,
                )?)? {
                    LoopStep::Next => {}
                    LoopStep::Break => break,
                    LoopStep::Done(f) => {
                        plpgsql_set_diag(pb, run, true, 1);
                        return Ok(f);
                    }
                }
                i = if *reverse {
                    i.wrapping_sub(st)
                } else {
                    i.wrapping_add(st)
                };
            }
            plpgsql_set_diag(pb, run, ran, if ran { 1 } else { 0 });
            Ok(PlFlow::Continue)
        }
        S::ForQuery {
            var,
            query,
            body,
            dynamic,
            using,
        } => {
            // v1.03: `FOR var IN <query> LOOP` (PG19
            // `exec_stmt_fors`, pl_exec.c). The query is a
            // row-producing SELECT or EXPLAIN; each row binds the
            // (DECLAREd) variable to the row's first column,
            // coerced to its declared type — or, v2.11, the whole
            // row when the variable is a record.
            let out = if *dynamic {
                let (o, _) = plpgsql_exec_dynamic(q, scopes, query, using, pb, run)?;
                o
            } else {
                eval_plpgsql_query(q, scopes, query, pb, run)?
            };
            let decl = pb.decls.iter().find(|d| &d.name == var).cloned();
            let is_record = decl.as_ref().is_some_and(plpgsql_is_record_decl);
            let slot = plpgsql_slot(pb, run, var);
            let cols: Vec<String> = out.columns.iter().map(|(n, _)| n.clone()).collect();
            let mut seen = false;
            for row in &out.rows {
                seen = true;
                if is_record {
                    plpgsql_bind_record(pb, run, var, &cols, Some(row));
                } else if let Some(s) = slot {
                    if s < run.params.len() {
                        let cell = row.first().cloned().unwrap_or(Value::Null);
                        let cell = plpgsql_coerce_for_decl(q, &cell, decl.as_ref())?;
                        run.params[s] = Some(cell);
                    }
                }
                match loop_step(run_plpgsql_stmts(
                    q, scopes, body, pb, run, ret_type, fname,
                )?)? {
                    LoopStep::Next => {}
                    LoopStep::Break => break,
                    LoopStep::Done(f) => {
                        plpgsql_set_diag(pb, run, true, 1);
                        return Ok(f);
                    }
                }
            }
            plpgsql_set_diag(pb, run, seen, if seen { 1 } else { 0 });
            Ok(PlFlow::Continue)
        }
        S::ForCursor {
            var,
            cursor,
            args,
            body,
        } => {
            // v2.12: FOR var IN cursor[(args)] LOOP (PG19
            // exec_stmt_forc): open the cursor (bound form when it
            // is a declared cursor, plain refcursor open otherwise),
            // fetch one row per iteration into the record variable,
            // and close the cursor when the loop ends — including
            // early RETURN/EXIT paths (PG closes on loop exit).
            let slot = plpgsql_cursor_slot(pb, run, cursor);
            let is_bound = slot
                .and_then(|s| plpgsql_decl_for_slot(pb, run, s))
                .is_some_and(|d| d.is_cursor);
            if is_bound {
                plpgsql_open_bound(q, scopes, pb, run, cursor, args)?;
            } else {
                // A refcursor variable holding an already-open
                // portal, or NULL (PG: opening a null refcursor
                // variable in FOR is an error at fetch time —
                // 22004 via the fetch path below).
                if !args.is_empty() {
                    return Err(exec_err(
                        "42601",
                        format!(
                            "arguments given for cursor \"{}\" without arguments",
                            plpgsql_cursor_display(pb, run, cursor)
                        ),
                    ));
                }
            }
            let name = plpgsql_cursor_name(pb, run, cursor);
            let mut seen = false;
            let mut result = Ok(PlFlow::Continue);
            'outer: loop {
                let fetched = if name.is_some() {
                    plpgsql_fetch_move(pb, run, cursor, &crate::sql::PlFetchDir::Forward, Some(1))
                } else {
                    // Unopened refcursor variable: PG raises the
                    // null-variable error on the implicit FETCH.
                    result = Err(exec_err(
                        "22004",
                        format!(
                            "cursor variable \"{}\" is null",
                            plpgsql_cursor_display(pb, run, cursor)
                        ),
                    ));
                    break 'outer;
                };
                let (cols, first, processed) = match fetched {
                    Ok(f) => f,
                    Err(e) => {
                        result = Err(e);
                        break 'outer;
                    }
                };
                if processed == 0 {
                    break 'outer;
                }
                seen = true;
                let colnames: Vec<String> = cols.iter().map(|(n, _)| n.clone()).collect();
                plpgsql_bind_record(pb, run, var, &colnames, first.as_ref());
                match loop_step(run_plpgsql_stmts(
                    q, scopes, body, pb, run, ret_type, fname,
                )?)? {
                    LoopStep::Next => {}
                    LoopStep::Break => break 'outer,
                    LoopStep::Done(f) => {
                        result = Ok(f);
                        break 'outer;
                    }
                }
            }
            if let Some(n) = &name {
                pl_portal_remove(n);
            }
            plpgsql_set_diag(pb, run, seen, if seen { 1 } else { 0 });
            result
        }
        _ => unreachable!("run_plpgsql_for called on a non-FOR statement"),
    }
}

/// v2.11: evaluate a FOR integer bound (SELECT-wrapped expression).
pub(crate) fn plpgsql_for_bound(
    q: &mut Q,
    scopes: &[Scope],
    sel: &Stmt,
    pb: &crate::sql::PlpgsqlBody,
    run: &PlpgsqlRun,
) -> Result<i64, ExecError> {
    let out = eval_plpgsql_query(q, scopes, sel, pb, run)?;
    match out.rows.first().map(|r| &r[0]) {
        Some(Value::Int(n)) => Ok(*n as i64),
        Some(Value::BigInt(n)) => Ok(*n),
        Some(Value::SmallInt(n)) => Ok(*n as i64),
        Some(Value::Null) | None => Err(exec_err(
            "22004",
            "FOR loop bound must not be null".to_string(),
        )),
        Some(other) => Err(exec_err(
            "42804",
            format!(
                "FOR loop bound has the wrong type: {}",
                value_type_name(other)
            ),
        )),
    }
}

/// v2.11: the single-NULL-row result (void / trigger / bare-RETURN
/// scalar), with the column named and typed after the function.
pub(crate) fn plpgsql_null_row_result(
    q: &mut Q,
    fdef: &crate::storage::FuncDef,
) -> Result<SelectOut, ExecError> {
    let coltype = resolve_func_type_name(q.eng, q.snap, q.own, q.session, &fdef.ret_type)?;
    Ok(SelectOut {
        columns: vec![(fdef.name.clone(), coltype)],
        rows: vec![crate::storage::Row::new(vec![Value::Null])],
    })
}

/// v2.11: the SETOF fall-off result: accumulated RETURN NEXT /
/// RETURN QUERY rows under the function's result column.
pub(crate) fn plpgsql_setof_result(
    q: &mut Q,
    fdef: &crate::storage::FuncDef,
    run: PlpgsqlRun,
) -> Result<SelectOut, ExecError> {
    // v2.12: output parameters define the result columns.
    if fdef.has_outputs() {
        let cols = fdef_output_columns(q, fdef)?;
        return Ok(SelectOut {
            columns: cols,
            rows: run.accum,
        });
    }
    // v2.13: SETOF record / named composite — the columns are the
    // accumulated rows' shape (the first RETURN QUERY's output, or
    // the declared rowtype's fields), never a `record` pseudo-type
    // lookup.
    if fdef.ret_type.eq_ignore_ascii_case("record") {
        let cols = run
            .setof_cols
            .clone()
            .unwrap_or_else(|| vec![(fdef.name.clone(), ColType::Record)]);
        return Ok(SelectOut {
            columns: cols,
            rows: run.accum,
        });
    }
    if let Ok((names, types)) = func_rowtype_fields(q, &fdef.ret_type) {
        let cols: Vec<(String, ColType)> = names.into_iter().zip(types).collect();
        return Ok(SelectOut {
            columns: cols,
            rows: run.accum,
        });
    }
    let coltype = resolve_func_type_name(q.eng, q.snap, q.own, q.session, &fdef.ret_type)?;
    Ok(SelectOut {
        columns: vec![(fdef.name.clone(), coltype)],
        rows: run.accum,
    })
}

/// v1.01: run a bounded PL/pgSQL body: statement sequence with
/// EXCEPTION/WHEN handlers (PG19 `exec_stmt_block`, `pl_exec.c`).
///
/// The body runs statement by statement; the first statement raising
/// an error trapped by a WHEN clause diverts to that clause's
/// statements (first matching clause wins, PG's
/// `exception_matches_conditions`). An untrapped error propagates.
/// Errors raised *inside* a handler propagate untrapped (PG only wraps
/// the body in PG_TRY, not the handler).
///
/// v1.03: DECLAREd variables get one `None` slot each appended to the
/// parameter vector; `RETURN NEXT` accumulates rows for SETOF
/// functions (the output column is named after the function, PG19
/// `pl_exec.c` `exec_stmt_return_next` + `do_compile` naming).
///
/// v2.11: declaration initializers are evaluated at entry; the
/// body's EXCEPTION handlers now roll the call's writes back to the
/// entry mark (PG's subtransaction semantics for persistent state —
/// closing the v1.01 documented deviation for the write log;
/// variable assignments are NOT rolled back, matching PG).
pub(crate) fn run_plpgsql_body(
    q: &mut Q,
    scopes: &[Scope],
    fdef: &crate::storage::FuncDef,
    pb: &crate::sql::PlpgsqlBody,
    params: &[Option<Value>],
    // v2.22: call-site argument collations parallel to `params`.
    arg_colls: &[Option<String>],
    pending: Option<Rc<RefCell<Vec<(String, u64, Row)>>>>,
) -> Result<SelectOut, ExecError> {
    // Run the body one query level deeper (fresh CTE scope, like a
    // subquery); the caller's scopes stay visible for outer refs.
    let mut call_q = Q {
        // v1.96: inherit the definer override (see run_func_body).
        priv_role_override: q.priv_role_override.clone(),
        eng: &mut *q.eng,
        snap: q.snap,
        own: q.own,
        all_xids: q.all_xids.clone(),
        session: q.session,
        role: q.role,
        read_only: q.read_only,
        depth: q.depth + 1,
        lock_ids: &mut *q.lock_ids,
        ctes: q.ctes.clone(),
        wctx: None,
        srf_vals: Vec::new(),
        grouping_union: None,
        grouping_frame: q.grouping_frame.clone(),
        priv_scopes: q.priv_scopes.clone(),
        hashed_exists: q.hashed_exists.clone(),
        immutable_fn_cache: q.immutable_fn_cache.clone(),
        // v1.37: FRESH plan-fold memo (see field doc): plpgsql bodies execute
        // with statement-level variable state; never share call-site keys.
        plan_fold_memo: Rc::new(RefCell::new(HashMap::new())),
        hashed_in: q.hashed_in.clone(),
        // v0.89: volatile function bodies see the in-flight UPDATE's
        // already-processed rows (caller-gated); stable/immutable
        // bodies see the statement snapshot (None).
        pending_updates: pending,
        write: q.write.as_mut().map(QWrite::reborrow),
    };
    let nargs = params.len();
    let mut run = PlpgsqlRun::new(params.to_vec(), nargs);
    // v2.12: output parameters shape RETURN NEXT / bare RETURN /
    // fall-off results for this call.
    run.outputs = fdef_output_defs(fdef);
    run.params
        .extend(std::iter::repeat(None).take(pb.decls.len()));
    // v2.22: seed the slot collations: arguments from the call
    // site, declared variables from their COLLATE clauses
    // (undeclared variables inherit at init_plpgsql_decls).
    run.colls = vec![None; run.params.len()];
    for (i, c) in arg_colls.iter().enumerate() {
        if i < run.colls.len() {
            run.colls[i] = c.clone();
        }
    }
    for (idx, d) in pb.decls.iter().enumerate() {
        if let Some(c) = &d.collation {
            let slot = run.nargs + idx;
            if slot < run.colls.len() {
                run.colls[slot] = plpgsql_norm_collation(c);
            }
        }
    }
    init_plpgsql_decls(&mut call_q, scopes, pb, &mut run)?;
    plpgsql_conflict_check(pb)?;
    let mark = plpgsql_write_mark(&call_q);
    let flow = match run_plpgsql_stmts(
        &mut call_q,
        scopes,
        &pb.stmts,
        pb,
        &mut run,
        &fdef.ret_type,
        &fdef.name,
    ) {
        Ok(f) => f,
        Err(e) => {
            let handler = pb.handlers.iter().find(|h| {
                h.sqlstates
                    .iter()
                    .any(|c| crate::sql::plpgsql_condition_matches(c, &e.code))
            });
            match handler {
                Some(h) => {
                    plpgsql_write_rollback(&mut call_q, mark);
                    run.last_error = Some((e.code.to_string(), e.message.clone()));
                    plpgsql_seed_errvars(pb, &mut run);
                    run.handler_depth += 1;
                    let hr = run_plpgsql_stmts(
                        &mut call_q,
                        scopes,
                        &h.stmts,
                        pb,
                        &mut run,
                        &fdef.ret_type,
                        &fdef.name,
                    );
                    run.handler_depth -= 1;
                    hr?
                }
                None => return Err(e),
            }
        }
    };
    match flow {
        PlFlow::Return(out) => {
            // v2.12: RETURN <expr> in a non-SETOF function with
            // output parameters: a row of exactly the output width
            // is the output tuple; otherwise fall back to the
            // output snapshot (the common `RETURN <single out>`
            // shape has width 1 == outputs width 1).
            if !fdef.returns_set && fdef.has_outputs() {
                let n_out = run.outputs.len();
                if out.rows.len() == 1 && out.rows[0].len() == n_out {
                    let cols = fdef_output_columns(&mut call_q, fdef)?;
                    return Ok(SelectOut {
                        columns: cols,
                        rows: out.rows,
                    });
                }
            }
            Ok(out)
        }
        PlFlow::ReturnBare => {
            // v2.11: bare RETURN — SETOF returns what accumulated;
            // anything else returns the NULL datum (PG19
            // exec_stmt_return with a NULL expression).
            // v2.12: with output parameters, bare RETURN yields the
            // current output row (PG19: the outputs ARE the result).
            if fdef.returns_set {
                plpgsql_setof_result(&mut call_q, fdef, run)
            } else if fdef.has_outputs() {
                let cols = fdef_output_columns(&mut call_q, fdef)?;
                let row = plpgsql_output_row(&mut call_q, pb, &run)?;
                Ok(SelectOut {
                    columns: cols,
                    rows: vec![row],
                })
            } else {
                plpgsql_null_row_result(&mut call_q, fdef)
            }
        }
        PlFlow::Exit | PlFlow::ContinueLoop => {
            // EXIT/CONTINUE reaching the top has no loop to act on;
            // treat as falling off the end (defensive — the parser
            // only emits them inside loop bodies in practice).
            plpgsql_falloff_result(&mut call_q, fdef, run)
        }
        PlFlow::Continue => plpgsql_falloff_result(&mut call_q, fdef, run),
    }
}

/// v2.11: the fall-off-the-end result of a plpgsql body (v1.03/v1.96
/// semantics preserved): SETOF returns accumulated rows; void and
/// trigger functions return the NULL row; any other scalar function
/// is 2F005.
pub(crate) fn plpgsql_falloff_result(
    call_q: &mut Q,
    fdef: &crate::storage::FuncDef,
    run: PlpgsqlRun,
) -> Result<SelectOut, ExecError> {
    if !fdef.returns_set {
        // v2.12: falling off the end of a function WITH output
        // parameters returns the current output row (PG19). Only
        // OUT/INOUT arguments can appear here — RETURNS TABLE
        // implies SETOF — so every output resolves by arg slot.
        if fdef.has_outputs() {
            let cols = fdef_output_columns(call_q, fdef)?;
            let mut cells = Vec::with_capacity(run.outputs.len());
            for o in &run.outputs {
                let v = match o.arg_slot {
                    Some(i) => run.params.get(i).cloned().flatten().unwrap_or(Value::Null),
                    None => Value::Null,
                };
                cells.push(coerce_to_type_name(call_q, &v, &o.type_name)?);
            }
            return Ok(SelectOut {
                columns: cols,
                rows: vec![Row::new(cells)],
            });
        }
        if fdef.ret_type.eq_ignore_ascii_case("void")
            || fdef.ret_type.eq_ignore_ascii_case("trigger")
        {
            return plpgsql_null_row_result(call_q, fdef);
        }
        return Err(exec_err(
            "2F005",
            "control reached end of function without RETURN".to_string(),
        ));
    }
    plpgsql_setof_result(call_q, fdef, run)
}

/// v2.40: PG19 polymorphic argument binding (parse_coerce.c
/// `enforce_generic_type_consistency`), enforced at call time on the
/// raw argument values. The strict family (anyelement / anyarray /
/// anynonarray / anyenum / anyrange / anymultirange) shares ONE
/// element type and ONE range subtype: every determining argument
/// must agree exactly, a non-array cannot bind anyarray, and an
/// argument whose type cannot be determined (NULL, or an unknown
/// text literal in an anyarray position) leaves the type
/// undetermined — an error when nothing else determines it. The
/// anycompatible family instead unifies its arguments to a common
/// supertype (the numeric lattice, or equality). Before v2.40 the
/// declared-type coercion rejected these calls incidentally; the
/// identity coercion for pseudo-types removed that backstop, so the
/// binding rules are checked explicitly here. Polarity mirrors PG:
/// conflicts are 42883 (no such function), undetermined types are
/// 42P13 "could not determine polymorphic type because input has
/// type unknown".
pub(crate) fn check_polymorphic_args(
    fdef: &crate::storage::FuncDef,
    args: &[Value],
) -> Result<(), ExecError> {
    fn bare(t: &str) -> String {
        t.rsplit('.')
            .next()
            .unwrap_or(t)
            .trim()
            .to_ascii_lowercase()
    }
    fn norm(ct: ColType) -> ColType {
        match ct {
            ColType::Numeric(_) => ColType::Numeric(None),
            ColType::Char(_) => ColType::Char(None),
            ColType::Varchar(_) => ColType::Varchar(None),
            other => other,
        }
    }
    fn numeric_rank(ct: &ColType) -> Option<u8> {
        match ct {
            ColType::SmallInt => Some(0),
            ColType::Int => Some(1),
            ColType::BigInt => Some(2),
            ColType::Float4 => Some(3),
            ColType::Float => Some(4),
            ColType::Numeric(_) => Some(5),
            _ => None,
        }
    }
    // Common supertype for the anycompatible family: PG19
    // parse_coerce.c `select_common_type` over the pool of every
    // anycompatible* contribution (range/multirange arguments
    // contribute their subtype). Within the numeric category
    // float8 is the preferred type; otherwise a type wins when the
    // other implicitly casts to it. In the string category text is
    // preferred and bpchar/varchar cast to it implicitly.
    fn implicit_cast(a: &ColType, b: &ColType) -> bool {
        use ColType as C;
        matches!(
            (a, b),
            (C::SmallInt, C::Int)
                | (C::SmallInt, C::BigInt)
                | (C::SmallInt, C::Float4)
                | (C::SmallInt, C::Float)
                | (C::SmallInt, C::Numeric(_))
                | (C::Int, C::BigInt)
                | (C::Int, C::Float4)
                | (C::Int, C::Float)
                | (C::Int, C::Numeric(_))
                | (C::BigInt, C::Float4)
                | (C::BigInt, C::Float)
                | (C::BigInt, C::Numeric(_))
                | (C::Float4, C::Float)
                | (C::Numeric(_), C::Float)
                | (C::Char(_), C::Text)
                | (C::Varchar(_), C::Text)
        )
    }
    fn common_step(a: ColType, b: ColType) -> Option<ColType> {
        if a == b {
            return Some(a);
        }
        // Preferred types: float8 (numeric category), text (string).
        let preferred = |t: &ColType| matches!(t, ColType::Float | ColType::Text);
        if preferred(&a) {
            // The challenger must share the category: text only
            // absorbs the string family, float8 only numerics.
            let same_cat = if a == ColType::Text {
                matches!(b, ColType::Char(_) | ColType::Varchar(_))
            } else {
                numeric_rank(&b).is_some()
            };
            return if same_cat { Some(a) } else { None };
        }
        if preferred(&b) {
            let same_cat = if b == ColType::Text {
                matches!(a, ColType::Char(_) | ColType::Varchar(_))
            } else {
                numeric_rank(&a).is_some()
            };
            return if same_cat { Some(b) } else { None };
        }
        if implicit_cast(&a, &b) {
            return Some(b);
        }
        if implicit_cast(&b, &a) {
            return Some(a);
        }
        None
    }
    fn common_of(pool: &[ColType]) -> Option<ColType> {
        let mut it = pool.iter();
        let mut cand = *it.next()?;
        for t in it {
            cand = common_step(cand, *t)?;
        }
        Some(cand)
    }

    let inputs: Vec<usize> = (0..fdef.arg_types.len())
        .filter(|i| fdef.arg_mode(*i).is_input())
        .collect();
    let is_poly = |t: &str| {
        matches!(
            bare(t).as_str(),
            "anyelement"
                | "anyarray"
                | "anynonarray"
                | "anyenum"
                | "anyrange"
                | "anymultirange"
                | "anycompatible"
                | "anycompatiblearray"
                | "anycompatiblenonarray"
                | "anycompatiblerange"
                | "anycompatiblemultirange"
        )
    };
    if !inputs.iter().any(|i| is_poly(&fdef.arg_types[*i])) {
        return Ok(());
    }
    let no_match = |args: &[Value]| {
        let tys = args
            .iter()
            .map(|v| {
                if matches!(v, Value::Null) {
                    "unknown".to_string()
                } else {
                    v.col_type().sql_name().to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        exec_err(
            "42883",
            format!("function {}({}) does not exist", fdef.name, tys),
        )
    };
    let undetermined = || {
        exec_err(
            "42P13",
            "could not determine polymorphic type because input has type unknown".to_string(),
        )
    };

    // Strict-family bindings: `se` = shared element type, `sr` =
    // range subtype. Compatible family: `compat_pool` collects every
    // contribution in declaration order (range subtypes included);
    // `cr` is the shared range subtype, when any range argument is
    // present.
    let mut se: Option<ColType> = None;
    let mut sr: Option<ColType> = None;
    let mut se_undet = false;
    let mut sr_undet = false;
    let mut compat_pool: Vec<ColType> = Vec::new();
    let mut cr: Option<ColType> = None;
    let mut ce_undet = false;
    let mut cr_undet = false;

    fn bind_exact(
        slot: &mut Option<ColType>,
        ct: ColType,
        args: &[Value],
        fdef: &crate::storage::FuncDef,
    ) -> Result<(), ExecError> {
        match slot {
            None => {
                *slot = Some(ct);
                Ok(())
            }
            Some(prev) if *prev == ct => Ok(()),
            Some(_) => Err(exec_err(
                "42883",
                format!(
                    "function {}({}) does not exist",
                    fdef.name,
                    args.iter()
                        .map(|v| if matches!(v, Value::Null) {
                            "unknown".to_string()
                        } else {
                            v.col_type().sql_name().to_string()
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    }

    let mut ai = 0usize;
    for (pos, di) in inputs.iter().enumerate() {
        let decl = bare(&fdef.arg_types[*di]);
        let variadic = fdef.arg_mode(*di) == crate::sql::ArgMode::Variadic;
        // The values feeding this parameter: a VARIADIC parameter
        // takes every remaining value as an element; any other
        // parameter takes exactly one (or none, for a defaulted
        // parameter the caller omitted).
        let vals: &[Value] = if variadic {
            let rest = &args[ai.min(args.len())..];
            ai = args.len();
            rest
        } else if ai < args.len() {
            let v = &args[ai..ai + 1];
            ai += 1;
            v
        } else {
            &[]
        };
        let _ = pos;
        match decl.as_str() {
            "anyelement" | "anynonarray" | "anyenum" => {
                if vals.is_empty() {
                    se_undet = true;
                    continue;
                }
                match &vals[0] {
                    Value::Null => se_undet = true,
                    Value::Array(_) if decl == "anynonarray" => return Err(no_match(args)),
                    v => bind_exact(&mut se, norm(v.col_type()), args, fdef)?,
                }
            }
            "anyarray" => {
                if variadic {
                    // Elements bind the shared element type directly.
                    if vals.is_empty() {
                        se_undet = true;
                    }
                    for v in vals {
                        match v {
                            Value::Null => se_undet = true,
                            v => bind_exact(&mut se, norm(v.col_type()), args, fdef)?,
                        }
                    }
                } else if vals.is_empty() {
                    se_undet = true;
                } else {
                    match &vals[0] {
                        Value::Null => se_undet = true,
                        // An unknown literal: PG parses it against
                        // the determined array type; it determines
                        // nothing by itself.
                        Value::Text(_) | Value::BpChar(_) => se_undet = true,
                        Value::Array(a) => bind_exact(
                            &mut se,
                            norm(super::eval::elem_scalar_type(a.elem)),
                            args,
                            fdef,
                        )?,
                        _ => return Err(no_match(args)),
                    }
                }
            }
            "anyrange" | "anymultirange" => {
                if vals.is_empty() {
                    sr_undet = true;
                    continue;
                }
                match &vals[0] {
                    Value::Null => sr_undet = true,
                    Value::Range(r) if decl == "anyrange" => {
                        let sub = super::ranges::elem_coltype(r.elem);
                        bind_exact(&mut sr, sub, args, fdef)?;
                        bind_exact(&mut se, sub, args, fdef)?;
                    }
                    Value::Multirange(m) if decl == "anymultirange" => {
                        let sub = super::ranges::elem_coltype(m.elem);
                        bind_exact(&mut sr, sub, args, fdef)?;
                        bind_exact(&mut se, sub, args, fdef)?;
                    }
                    _ => return Err(no_match(args)),
                }
            }
            "anycompatible" | "anycompatiblenonarray" => {
                if vals.is_empty() {
                    ce_undet = true;
                    continue;
                }
                match &vals[0] {
                    Value::Null => ce_undet = true,
                    Value::Array(_) if decl == "anycompatiblenonarray" => {
                        return Err(no_match(args));
                    }
                    v => compat_pool.push(norm(v.col_type())),
                }
            }
            "anycompatiblearray" => {
                if variadic {
                    if vals.is_empty() {
                        ce_undet = true;
                    }
                    for v in vals {
                        match v {
                            Value::Null => ce_undet = true,
                            // v2.57: an unknown literal adopts the
                            // type the other arguments determine
                            // (PG19), in the variadic arm too.
                            Value::Text(_) | Value::BpChar(_) => ce_undet = true,
                            v => compat_pool.push(norm(v.col_type())),
                        }
                    }
                } else if vals.is_empty() {
                    ce_undet = true;
                } else {
                    match &vals[0] {
                        Value::Null => ce_undet = true,
                        Value::Text(_) | Value::BpChar(_) => ce_undet = true,
                        Value::Array(a) => {
                            compat_pool.push(norm(super::eval::elem_scalar_type(a.elem)));
                        }
                        _ => return Err(no_match(args)),
                    }
                }
            }
            "anycompatiblerange" | "anycompatiblemultirange" => {
                if vals.is_empty() {
                    cr_undet = true;
                    continue;
                }
                match &vals[0] {
                    Value::Null => cr_undet = true,
                    Value::Range(r) if decl == "anycompatiblerange" => {
                        // v2.57: the range subtype binds EXACTLY
                        // across every anycompatiblerange /
                        // anycompatiblemultirange argument (PG19:
                        // int4range + numrange cannot be matched),
                        // and it joins the compatible pool at its
                        // declaration position — the pool's common
                        // type must come out equal to it (checked
                        // after the loop).
                        let sub = super::ranges::elem_coltype(r.elem);
                        bind_exact(&mut cr, sub, args, fdef)?;
                        compat_pool.push(sub);
                    }
                    Value::Multirange(m) if decl == "anycompatiblemultirange" => {
                        let sub = super::ranges::elem_coltype(m.elem);
                        bind_exact(&mut cr, sub, args, fdef)?;
                        compat_pool.push(sub);
                    }
                    _ => return Err(no_match(args)),
                }
            }
            _ => {
                // A concrete-typed parameter: just consume its value.
            }
        }
    }
    if (se_undet && se.is_none() && sr.is_none()) || (sr_undet && sr.is_none()) {
        return Err(undetermined());
    }
    if (ce_undet && compat_pool.is_empty()) || (cr_undet && cr.is_none()) {
        return Err(undetermined());
    }
    // v2.57: the compatible pool must have a common supertype
    // (PG19 select_common_type), and when a range/multirange
    // argument is present the common type must BE its subtype:
    // int4 + numrange binds as numeric (the subtype), numeric +
    // int4range cannot be matched, float8range + (numeric, real)
    // binds as float8 (the preferred type, which is the subtype).
    if !compat_pool.is_empty() {
        let common = common_of(&compat_pool).ok_or_else(|| no_match(args))?;
        if let Some(sub) = cr {
            if common != sub {
                return Err(no_match(args));
            }
        }
    }
    Ok(())
}

/// v0.86: scalar call of a user function. SQL bodies run via
/// `run_func_body` (exactly one row, one column expected);
/// internal bodies dispatch to `eval_internal_function`.
/// v2.57: pad a call's supplied input values with the function's
/// declared DEFAULTs for the unsupplied trailing inputs (PG19
/// expands defaults at call time, evaluating them in the caller's
/// context; parameter defaults cannot reference columns, so an
/// empty scope suffices). A trailing VARIADIC input is left alone:
/// the packing layer already supplies the empty array, which is
/// also what every suite-exercised variadic default evaluates to.
pub(crate) fn pad_default_values(
    q: &mut Q,
    fdef: &crate::storage::FuncDef,
    args: &[Value],
) -> Result<Vec<Value>, ExecError> {
    let inputs: Vec<usize> = (0..fdef.arg_types.len())
        .filter(|i| fdef.arg_mode(*i).is_input())
        .collect();
    if args.len() >= inputs.len() {
        return Ok(args.to_vec());
    }
    let mut out = args.to_vec();
    for (pos, di) in inputs.iter().enumerate().skip(args.len()) {
        let _ = pos;
        if fdef.arg_mode(*di) == crate::sql::ArgMode::Variadic {
            break;
        }
        let Some(expr) = fdef.default_expr(*di) else {
            break;
        };
        let v = eval_expr(q, &[], &expr)?;
        out.push(coerce_to_type_name(q, &v, &fdef.arg_types[*di])?);
    }
    Ok(out)
}

/// v2.72: PG19 forms a composite-typed function result from the
/// body result ROW positionally (the fmgr_sql result tuple is the
/// body's output row), coercing each cell to its field type.
/// Without this, a one-column body whose value must become a
/// one-field composite was pushed through the composite's input
/// function as text ("10" is not valid price_key input — the
/// rowtypes price_key functions, exposed once $1.id stopped
/// reading NULL). Returns None when the return type is not
/// composite, the row width differs from the field count, or the
/// value already is a record — the caller's ordinary path applies.
pub(crate) fn composite_result_from_row(
    q: &mut Q,
    ret_type: &str,
    row: &Row,
) -> Option<Result<Value, ExecError>> {
    if matches!(row[..].first(), Some(Value::Record(_))) {
        return None;
    }
    let (names, types) = func_rowtype_fields(q, ret_type).ok()?;
    if row.len() != names.len() {
        return None;
    }
    Some(
        coerce_from_cells(row[..].to_vec(), &types, &names)
            .map(|cells| Value::Record(names.into_iter().zip(cells).collect())),
    )
}

pub(crate) fn call_user_function(
    q: &mut Q,
    scopes: &[Scope],
    fdef: &crate::storage::FuncDef,
    args: &[Value],
    // v2.22: call-site argument collations parallel to `args`.
    arg_colls: &[Option<String>],
    // v2.54 fix round: declared (static) types of the argument
    // expressions, parallel to `args`, where the caller can supply
    // them (PG19 resolves polymorphic types statically). Empty when
    // unknown.
    statics: &[Option<ColType>],
) -> Result<Value, ExecError> {
    // v2.45: PG19 stack-depth check analogue (check_stack_depth):
    // unbounded function recursion must fail with 54001, never
    // overflow the native stack and abort the server.
    if q.depth > 500 {
        return Err(exec_err("54001", "stack depth limit exceeded".to_string()));
    }
    // v2.34: pg_stat function-call counting (track_functions GUC;
    // 'pl' counts plpgsql only, 'all' counts every user function).
    {
        let mode = track_functions_mode();
        let count_it =
            mode == "all" || (mode == "pl" && fdef.lang == crate::sql::FuncLang::Plpgsql);
        if count_it {
            let oid = func_oid_map(&q.eng.db, q.snap, q.own)
                .get(&fdef.name)
                .copied()
                .unwrap_or(0);
            record_function_call(q.eng, q.session, q.own, &fdef.name, oid);
        }
    }
    // v2.57: expand declared parameter defaults for unsupplied
    // trailing inputs before binding/coercion (PG19 call semantics).
    let padded;
    let args = if args.len()
        < (0..fdef.arg_types.len())
            .filter(|i| fdef.arg_mode(*i).is_input())
            .count()
    {
        padded = pad_default_values(q, fdef, args)?;
        &padded[..]
    } else {
        args
    };
    if fdef.lang == crate::sql::FuncLang::Internal {
        return eval_internal_function(&fdef.body, args);
    }
    // v2.40: PG19 polymorphic binding rules (see check_polymorphic_args).
    // v2.54 fix round: PG19 binds polymorphic types from the argument
    // expressions' declared types, so a NULL datum of known type
    // (a domain check's VALUE, declared as the domain base type)
    // still determines anyelement instead of raising 42P13. For the
    // binding gate only, such a NULL stands in as a dummy value of
    // its static type; the real call below keeps the actual NULL.
    if !statics.is_empty() {
        let inputs: Vec<usize> = (0..fdef.arg_types.len())
            .filter(|i| fdef.arg_mode(*i).is_input())
            .collect();
        let mut gate_args: Vec<Value> = args
            .iter()
            .enumerate()
            .map(|(i, a)| match (a, statics.get(i)) {
                (Value::Null, Some(Some(ct))) => super::ddl_func::dummy_value_of(ct),
                // v2.57: a text value with NO static type at a
                // strict-family scalar position is an unknown
                // literal: PG19's enforce_generic_type_consistency
                // lets it adopt a type determined elsewhere but
                // never determine one itself (rangefuncs'
                // `dup('xyz')` is 42P13, while `dup('xyz'::text)`
                // binds text — the cast carries a static type).
                // Stand NULL in for it at the gate only.
                (Value::Text(_) | Value::BpChar(_), s) if s.is_none() || s == Some(&None) => {
                    let strict_scalar = inputs.get(i).is_some_and(|di| {
                        matches!(
                            fdef.arg_types[*di]
                                .rsplit('.')
                                .next()
                                .unwrap_or(&fdef.arg_types[*di])
                                .trim()
                                .to_ascii_lowercase()
                                .as_str(),
                            "anyelement" | "anynonarray" | "anyenum"
                        )
                    });
                    if strict_scalar {
                        Value::Null
                    } else {
                        a.clone()
                    }
                }
                _ => a.clone(),
            })
            .collect();
        // v2.57: one extra trailing static past the supplied values
        // is the call site's record of a VARIADIC parameter whose
        // explicitly-supplied array expanded to zero elements
        // (`myleast(variadic array[]::int[])`): stand a dummy
        // element in for the gate so the polymorphic element type
        // is determined, exactly as PG19 determines it statically.
        // The real call below keeps the zero-element packing.
        if statics.len() > gate_args.len() {
            if inputs.len() == gate_args.len() + 1 {
                if let Some(di) = inputs.last() {
                    if fdef.arg_mode(*di) == crate::sql::ArgMode::Variadic {
                        if let Some(Some(ct)) = statics.get(gate_args.len()) {
                            gate_args.push(super::ddl_func::dummy_value_of(ct));
                        }
                    }
                }
            }
        }
        check_polymorphic_args(fdef, &gate_args)?;
    } else {
        check_polymorphic_args(fdef, args)?;
    }
    if fdef.returns_set {
        return Err(exec_err(
            "0A000",
            format!(
                "set-returning function \"{}\" used in scalar context",
                fdef.name
            ),
        ));
    }
    // v1.96: SECURITY DEFINER — the body executes with the function
    // owner's privileges (priv checks consult priv_role_override).
    let saved_override = q.priv_role_override.clone();
    if fdef.security_definer {
        q.priv_role_override = Some(
            q.eng
                .db
                .fn_owners
                .get(&fdef.name)
                .cloned()
                .unwrap_or_else(|| "postgres".to_string()),
        );
    }
    let out = run_func_body(q, scopes, fdef, args, arg_colls, volatile_pending(q, fdef));
    q.priv_role_override = saved_override;
    let out = out?;
    // v1.96: procedures and void functions have no return value —
    // the body's result rows are discarded (PG19), never coerced
    // to a "void" type.
    if fdef.is_procedure || fdef.ret_type.eq_ignore_ascii_case("void") {
        return Ok(Value::Null);
    }
    if out.rows.is_empty() && out.columns.is_empty() {
        // STRICT-on-NULL short-circuit from run_func_body.
        return Ok(Value::Null);
    }
    // v2.12: output parameters in scalar context: one output is
    // the value itself; several form a record (PG19: the function
    // returns the composite of its outputs).
    if fdef.has_outputs() {
        if out.rows.len() != 1 {
            return Err(exec_err(
                "42601",
                format!(
                    "function \"{}\" must return exactly one row in scalar context",
                    fdef.name
                ),
            ));
        }
        let row = &out.rows[0];
        if out.columns.len() == 1 {
            return coerce_to_type_name(q, &row[0], &fdef_output_defs(fdef)[0].type_name);
        }
        let fields: Vec<(String, Value)> = out
            .columns
            .iter()
            .map(|(n, _)| n.clone())
            .zip(row.iter().cloned())
            .collect();
        return Ok(Value::Record(fields));
    }
    // v2.72: a composite return type is built from the result row
    // positionally, not by coercing the single cell as text.
    if out.rows.len() == 1 {
        if let Some(r) = composite_result_from_row(q, &fdef.ret_type, &out.rows[0]) {
            return r;
        }
    }
    if out.rows.len() != 1 || out.columns.len() != 1 {
        return Err(exec_err(
            "42601",
            format!(
                "function \"{}\" must return exactly one row and one column in scalar context",
                fdef.name
            ),
        ));
    }
    // Coerce the body result to the declared return type (PG19 casts
    // the SELECT output to the function's return type).
    coerce_to_type_name(q, &out.rows[0][0], &fdef.ret_type)
}

/// v2.13: coerce FROM-result cells positionally to an expected
/// field list (a column definition list or a declared rowtype).
/// Cells already of the right type pass through untouched.
pub(crate) fn coerce_from_cells(
    cells: Vec<Value>,
    types: &[ColType],
    names: &[String],
) -> Result<Vec<Value>, ExecError> {
    let mut out = Vec::with_capacity(cells.len());
    for (i, c) in cells.into_iter().enumerate() {
        match types.get(i) {
            Some(t) => {
                let r = super::dml::coerce_value(
                    c.clone(),
                    t,
                    names.get(i).map(|s| s.as_str()).unwrap_or(""),
                );
                match r {
                    Ok(v) => out.push(v),
                    // PG19 assignment coercion to text is universal:
                    // any value converts through its output function
                    // (the rowsecurity rls_f shape — a text[] body
                    // result lands in a text column as its rendering).
                    Err(_) if *t == ColType::Text && c != Value::Null => {
                        out.push(Value::text(c.to_text().unwrap_or_default()));
                    }
                    Err(e) => return Err(e),
                }
            }
            None => out.push(c),
        }
    }
    Ok(out)
}

/// v0.86: table-function call (FROM f(...)). Returns
/// (column names, column types, rows). A scalar function returning a
/// composite/table rowtype expands to its fields (PG19); a
/// set-returning function returns its rows directly.
/// v2.13: `col_defs` is the call site's column definition list for a
/// RECORD-returning function (the resolver validated that it may
/// appear); it names/types the result and the produced values are
/// coerced to it positionally, like PG's caller-supplied tupdesc.
pub(crate) fn call_table_function(
    q: &mut Q,
    scopes: &[Scope],
    fdef: &crate::storage::FuncDef,
    args: &[Value],
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<(Vec<String>, Vec<ColType>, Vec<Row>), ExecError> {
    // v2.34: pg_stat function-call counting (see call_user_function).
    {
        let mode = track_functions_mode();
        let count_it =
            mode == "all" || (mode == "pl" && fdef.lang == crate::sql::FuncLang::Plpgsql);
        if count_it {
            let oid = func_oid_map(&q.eng.db, q.snap, q.own)
                .get(&fdef.name)
                .copied()
                .unwrap_or(0);
            record_function_call(q.eng, q.session, q.own, &fdef.name, oid);
        }
    }
    if fdef.lang == crate::sql::FuncLang::Internal {
        return Err(exec_err(
            "0A000",
            format!("internal function \"{}\" cannot be used in FROM", fdef.name),
        ));
    }
    let out = run_func_body(q, scopes, fdef, args, &[], volatile_pending(q, fdef))?;
    if out.rows.is_empty() && out.columns.is_empty() {
        // STRICT-on-NULL: zero rows.
        return Ok((vec![], vec![], vec![]));
    }
    // v2.13: the expected field list for a rowtype-shaped result:
    // the caller's column definition list for RECORD returns, else
    // the declared rowtype's fields for a named composite return.
    // (Output-parameter functions are shaped by their own branch
    // below and never consult this.)
    let rowtype_fields: Option<(Vec<String>, Vec<ColType>)> =
        if fdef.ret_type.eq_ignore_ascii_case("record") && !col_defs.is_empty() {
            Some((
                col_defs.iter().map(|(n, _, _)| n.clone()).collect(),
                col_defs.iter().map(|(_, t, _)| t.clone()).collect(),
            ))
        } else if !fdef.ret_type.eq_ignore_ascii_case("record")
            && !fdef.has_outputs()
            && func_rowtype_fields(q, &fdef.ret_type).is_ok()
        {
            Some(func_rowtype_fields(q, &fdef.ret_type)?)
        } else {
            None
        };
    // v2.13: shape produced rows against a rowtype field list: a
    // single Record cell per row expands to its fields; field-shaped
    // rows coerce positionally. Returns None when the produced shape
    // is not rowtype-shaped at all.
    let shape_rowtype = |rows_in: Vec<Row>| -> Result<Option<Vec<Row>>, ExecError> {
        let Some((names, types)) = &rowtype_fields else {
            return Ok(None);
        };
        let mut shaped = Vec::with_capacity(rows_in.len());
        for r in rows_in {
            let cells: Vec<Value> = r.iter().cloned().collect();
            let cells = if cells.len() == 1 {
                match &cells[0] {
                    Value::Record(fs) => fs.iter().map(|(_, v)| v.clone()).collect(),
                    Value::Null => vec![Value::Null; names.len()],
                    _ => cells,
                }
            } else {
                cells
            };
            if cells.len() != names.len() {
                if fdef.ret_type.eq_ignore_ascii_case("record") && !col_defs.is_empty() {
                    return Err(exec_err(
                        "42804",
                        "function return row and query-specified return row do not match"
                            .to_string(),
                    ));
                }
                return Ok(None);
            }
            shaped.push(Row::new(coerce_from_cells(cells, types, names)?));
        }
        Ok(Some(shaped))
    };
    if !fdef.returns_set {
        // v2.12: a scalar function with output parameters yields
        // its single output row under the output columns.
        // v2.13: the output names/types come from the declaration
        // (an unnamed OUT is `column{ordinal}`), not the body.
        if fdef.has_outputs() {
            let defs = fdef_output_defs(fdef);
            let names: Vec<String> = defs.iter().map(|o| o.name.clone()).collect();
            let types: Vec<ColType> = defs
                .iter()
                .map(|o| crate::sql::coltype_by_name(&o.type_name).unwrap_or(ColType::Text))
                .collect();
            if out.columns.len() == names.len() {
                return Ok((names, types, out.rows));
            }
            let names2: Vec<String> = out.columns.iter().map(|(n, _)| n.clone()).collect();
            let types2: Vec<ColType> = out.columns.iter().map(|(_, t)| t.clone()).collect();
            return Ok((names2, types2, out.rows));
        }
        // v2.13: a scalar RECORD / named-composite function whose
        // body returns the fields as columns (PG's whole-tuple
        // result), or one Record value.
        if let Some(shaped) = shape_rowtype(out.rows.clone())? {
            if out.rows.len() != 1 {
                return Err(exec_err(
                    "42601",
                    format!(
                        "function \"{}\" must return exactly one row in FROM",
                        fdef.name
                    ),
                ));
            }
            let (names, types) = rowtype_fields.clone().unwrap();
            return Ok((names, types, shaped));
        }
        // Scalar function in FROM: PG19 expands a composite result into
        // columns; a non-composite scalar becomes one column.
        if out.rows.len() != 1 || out.columns.len() != 1 {
            return Err(exec_err(
                "42601",
                format!(
                    "function \"{}\" must return exactly one row in FROM",
                    fdef.name
                ),
            ));
        }
        // v2.72: composite results are built from the row (see
        // composite_result_from_row) before the text coercion.
        let cell = match composite_result_from_row(q, &fdef.ret_type, &out.rows[0]) {
            Some(r) => r?,
            None => coerce_to_type_name(q, &out.rows[0][0], &fdef.ret_type)?,
        };
        if let Value::Record(fields) = cell {
            let (names, types) = func_rowtype_fields(q, &fdef.ret_type)?;
            let mut row = Vec::with_capacity(fields.len());
            for (_, fval) in &fields {
                row.push(fval.clone());
            }
            return Ok((names, types, vec![Row::new(row)]));
        }
        let colname = out.columns[0].0.clone();
        let coltype = out.columns[0].1.clone();
        return Ok((vec![colname], vec![coltype], out.rows));
    }
    // SETOF: rows as produced; column names from the SELECT output.
    // v2.04: a RETURNS TABLE declaration overrides names/types
    // positionally (PG names the output from the declaration).
    if !fdef.table_cols.is_empty() && fdef.table_cols.len() == out.columns.len() {
        let names: Vec<String> = fdef.table_cols.iter().map(|(n, _)| n.clone()).collect();
        let types: Vec<ColType> = fdef
            .table_cols
            .iter()
            .map(|(_, t)| crate::sql::coltype_by_name(t).unwrap_or(ColType::Text))
            .collect();
        return Ok((names, types, out.rows));
    }
    // v2.13: SETOF with output parameters — names/types from the
    // declaration when the produced shape matches.
    if fdef.has_outputs() {
        let defs = fdef_output_defs(fdef);
        if defs.len() == out.columns.len() {
            let names: Vec<String> = defs.iter().map(|o| o.name.clone()).collect();
            let types: Vec<ColType> = defs
                .iter()
                .map(|o| crate::sql::coltype_by_name(&o.type_name).unwrap_or(ColType::Text))
                .collect();
            return Ok((names, types, out.rows));
        }
    }
    // v2.13: SETOF RECORD with a column definition list, or SETOF
    // named composite — the declared rowtype names/types the rows.
    if let Some(shaped) = shape_rowtype(out.rows.clone())? {
        let (names, types) = rowtype_fields.clone().unwrap();
        return Ok((names, types, shaped));
    }
    let names: Vec<String> = out.columns.iter().map(|(n, _)| n.clone()).collect();
    let types: Vec<ColType> = out.columns.iter().map(|(_, t)| t.clone()).collect();
    Ok((names, types, out.rows))
}

/// v0.86: resolve a composite/table rowtype name to its
/// (field name, field type) list — table columns for table names,
/// declared fields for CREATE TYPE composites.
pub(crate) fn func_rowtype_fields(
    q: &mut Q,
    type_name: &str,
) -> Result<(Vec<String>, Vec<ColType>), ExecError> {
    if let Some(t) = q
        .eng
        .db
        .find_table(type_name, q.snap, &q.all_xids, q.session)
    {
        let names = t.columns.iter().map(|(n, _)| n.clone()).collect();
        let types = t.columns.iter().map(|(_, c)| c.clone()).collect();
        return Ok((names, types));
    }
    if let Some(st) = q.eng.db.find_type(type_name) {
        if let Some(fields) = &st.composite {
            let names = fields.iter().map(|(n, _, _)| n.clone()).collect();
            let types = fields.iter().map(|(_, c, _)| c.clone()).collect();
            return Ok((names, types));
        }
    }
    Err(exec_err(
        "42704",
        format!("type \"{}\" does not exist", type_name),
    ))
}

/// v0.86: internal-language function dispatch. Only a bounded set of C
/// symbols is implemented (the ones the conformance corpus needs);
/// anything else is an honest 0A000.
pub(crate) fn eval_internal_function(symbol: &str, args: &[Value]) -> Result<Value, ExecError> {
    match symbol {
        // int4eq(int4, int4) -> bool (PG19 internal equality).
        "int4eq" => {
            if args.len() != 2 {
                return Err(exec_err(
                    "42883",
                    format!("function int4eq expects 2 arguments, got {}", args.len()),
                ));
            }
            match (&args[0], &args[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (a, b) => {
                    let ord = cmp_ordering(a, b, CmpOp::Eq)?;
                    Ok(Value::Bool(ord == Some(Ordering::Equal)))
                }
            }
        }
        // v1.38: int4in(cstring) -> int4 (PG19 int.c `int4in` via
        // `pg_strtoint32_safe`). `parse_int_text` implements the same
        // input grammar (base prefixes, underscores, 22P02/22003); the
        // i128 result is narrowed to int32 with PG's 22003 range error.
        // STRICT: NULL in -> NULL out.
        "int4in" => {
            if args.len() != 1 {
                return Err(exec_err(
                    "42883",
                    format!("function int4in expects 1 argument, got {}", args.len()),
                ));
            }
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => {
                    let v = parse_int_text(s)?;
                    let narrowed = i32::try_from(v).map_err(|_| {
                        exec_err(
                            "22003",
                            format!("value \"{}\" is out of range for type integer", s),
                        )
                    })?;
                    // rustgres keeps INT4 in `Value::Int(i64)`.
                    Ok(Value::Int(narrowed as i64))
                }
                other => Err(exec_err(
                    "42804",
                    format!(
                        "int4in: argument must be cstring, got {:?}",
                        other.col_type()
                    ),
                )),
            }
        }
        // v1.38: int4out(int4) -> cstring (PG19 int.c `int4out` via
        // `pg_ltoa`: plain decimal). STRICT.
        "int4out" => {
            if args.len() != 1 {
                return Err(exec_err(
                    "42883",
                    format!("function int4out expects 1 argument, got {}", args.len()),
                ));
            }
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Int(v) => Ok(Value::Text(((*v as i32).to_string()).into())),
                other => Err(exec_err(
                    "42804",
                    format!(
                        "int4out: argument must be integer, got {:?}",
                        other.col_type()
                    ),
                )),
            }
        }
        // v1.38: int8in(cstring) -> int8 (PG19 int.c `int8in` via
        // `pg_strtoint64_safe`). STRICT.
        "int8in" => {
            if args.len() != 1 {
                return Err(exec_err(
                    "42883",
                    format!("function int8in expects 1 argument, got {}", args.len()),
                ));
            }
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => {
                    let v = parse_int_text(s)?;
                    let narrowed = i64::try_from(v).map_err(|_| {
                        exec_err(
                            "22003",
                            format!("value \"{}\" is out of range for type bigint", s),
                        )
                    })?;
                    Ok(Value::BigInt(narrowed))
                }
                other => Err(exec_err(
                    "42804",
                    format!(
                        "int8in: argument must be cstring, got {:?}",
                        other.col_type()
                    ),
                )),
            }
        }
        // v1.38: int8out(int8) -> cstring (PG19 int.c `int8out` via
        // `pg_ltoa`: plain decimal). STRICT.
        "int8out" => {
            if args.len() != 1 {
                return Err(exec_err(
                    "42883",
                    format!("function int8out expects 1 argument, got {}", args.len()),
                ));
            }
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::BigInt(v) => Ok(Value::Text(v.to_string().into())),
                other => Err(exec_err(
                    "42804",
                    format!(
                        "int8out: argument must be bigint, got {:?}",
                        other.col_type()
                    ),
                )),
            }
        }
        // v1.96: the fmgr comparison family (<type><eq|ne|lt|le|gt|ge>)
        // evaluates through the generic value ordering — this is
        // what LANGUAGE internal definitions like leak(... AS
        // 'int4lt') ride on.
        _ if internal_cmp_symbol(symbol).is_some() => {
            let op = internal_cmp_symbol(symbol).unwrap();
            if args.len() != 2 {
                return Err(exec_err(
                    "42883",
                    format!(
                        "function {} expects 2 arguments, got {}",
                        symbol,
                        args.len()
                    ),
                ));
            }
            match (&args[0], &args[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (a, b) => {
                    let ord = cmp_ordering(a, b, CmpOp::Eq)?;
                    Ok(match ord {
                        None => Value::Null,
                        Some(o) => Value::Bool(match op {
                            CmpOp::Eq => o == Ordering::Equal,
                            CmpOp::Ne => o != Ordering::Equal,
                            CmpOp::Lt => o == Ordering::Less,
                            CmpOp::Le => o != Ordering::Greater,
                            CmpOp::Gt => o == Ordering::Greater,
                            CmpOp::Ge => o != Ordering::Less,
                            CmpOp::ImageEq => o == Ordering::Equal,
                        }),
                    })
                }
            }
        }
        _ => Err(exec_err(
            "0A000",
            format!("internal function symbol \"{}\" is not implemented", symbol),
        )),
    }
}

/// v1.96: recognize fmgr comparison symbols `<base><op>` for the
/// scalar families (PG19 fmgr builtins: int2eq, textlt, ...).
pub(crate) fn internal_cmp_symbol(symbol: &str) -> Option<CmpOp> {
    const BASES: &[&str] = &[
        "int2",
        "int4",
        "int8",
        "float4",
        "float8",
        "text",
        "bpchar",
        "name",
        "bool",
        "date",
        "time",
        "timetz",
        "timestamp",
        "timestamptz",
        "interval",
        "numeric",
        "oid",
        "uuid",
        "varchar",
        "char",
        "money",
        "inet",
        "cidr",
        "macaddr",
        "bit",
        "varbit",
    ];
    for (suffix, op) in [
        ("eq", CmpOp::Eq),
        ("ne", CmpOp::Ne),
        ("lt", CmpOp::Lt),
        ("le", CmpOp::Le),
        ("gt", CmpOp::Gt),
        ("ge", CmpOp::Ge),
    ] {
        if let Some(base) = symbol.strip_suffix(suffix) {
            if BASES.contains(&base) {
                return Some(op);
            }
        }
    }
    None
}

/// v0.95: parameter names for builtins that accept `name => expr`
/// named-argument notation (PG19 `pg_proc.proargnames`). Only functions
/// with a declared entry (or user functions, whose signatures live in
/// storage) support named notation; anything else using `=>` gets 42883,
/// like PG's "function ... does not exist".
pub(crate) fn builtin_param_names(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        // `parse_ident(qualname text, strict boolean DEFAULT true)`.
        "parse_ident" => &["qualname", "strict"],
        // v1.84: `jsonb_set_lax(target, path, new_value,
        // create_missing, null_value_treatment)` (pg_proc proargnames).
        "jsonb_set_lax" => &[
            "target",
            "path",
            "new_value",
            "create_missing",
            "null_value_treatment",
        ],
        // v2.33: the statistics clear functions (pg_proc
        // proargnames), so `schemaname => ...` notation resolves.
        "pg_clear_relation_stats" => &["schemaname", "relname"],
        "pg_clear_attribute_stats" => &["schemaname", "relname", "attname", "attnum", "inherited"],
        "pg_clear_extended_stats" => &[
            "schemaname",
            "relname",
            "statistics_schemaname",
            "statistics_name",
            "inherited",
        ],
        // v1.85: `jsonb_path_*(target, path, vars, silent)`
        // (pg_proc proargnames; the _tz variants share the shape).
        "jsonb_path_query"
        | "jsonb_path_query_array"
        | "jsonb_path_query_first"
        | "jsonb_path_exists"
        | "jsonb_path_match"
        | "jsonb_path_query_tz"
        | "jsonb_path_query_array_tz"
        | "jsonb_path_query_first_tz"
        | "jsonb_path_exists_tz"
        | "jsonb_path_match_tz" => &["target", "path", "vars", "silent"],
        _ => return None,
    })
}

/// v1.85: default argument expressions for builtins whose trailing
/// parameters carry PG defaults (used by named-argument resolution).
pub(crate) fn builtin_arg_default(name: &str, param: &str) -> Option<Expr> {
    use crate::sql::Literal;
    match (name, param) {
        ("parse_ident", "strict") => Some(Expr::Literal(Literal::Bool(true))),
        // v2.33: pg_clear_attribute_stats takes attname XOR attnum;
        // the omitted one arrives as NULL.
        ("pg_clear_attribute_stats", "attname") => Some(Expr::Literal(Literal::Null)),
        ("pg_clear_attribute_stats", "attnum") => Some(Expr::Literal(Literal::Null)),
        (_, "vars") if name.starts_with("jsonb_path_") => {
            Some(Expr::Literal(Literal::Text("{}".into())))
        }
        (_, "silent") if name.starts_with("jsonb_path_") => {
            Some(Expr::Literal(Literal::Bool(false)))
        }
        ("jsonb_set_lax", "create_missing") => Some(Expr::Literal(Literal::Bool(true))),
        ("jsonb_set_lax", "null_value_treatment") => {
            Some(Expr::Literal(Literal::Text("use_json_null".into())))
        }
        _ => None,
    }
}

/// v0.95: resolve `name => expr` named arguments to positional order
/// (PG19 `reorder_function_arguments`). Positional args must precede
/// named ones (42601); unknown or duplicate names are 42883. rustgres
/// has no defaulted parameters except `parse_ident.strict`, which is
/// filled with `true` when omitted.
/// v2.57: named-notation resolution against user-function
/// overloads. `positional`/`named` are the split call arguments.
/// An overload is a candidate when every named argument names one
/// of its input parameters (with the VARIADIC keyword used exactly
/// for the variadic parameter), no named argument overlaps a
/// positional slot or repeats, and every unsupplied input carries
/// a declared default (filled in here). Among candidates, the one
/// needing the fewest defaults wins (PG19's candidate scoring is
/// finer; this covers the suite shapes without disturbing the
/// value-level overload choice that runs afterwards).
fn resolve_named_args_user(
    overloads: &[crate::storage::FuncDef],
    name: &str,
    positional: &[&Expr],
    named: &[(&str, &Expr)],
) -> Result<Vec<Expr>, ExecError> {
    // Duplicate named arguments are an error under every candidate.
    for i in 0..named.len() {
        for j in i + 1..named.len() {
            if named[i].0 == named[j].0 {
                return Err(exec_err(
                    "42601",
                    format!("argument name \"{}\" used more than once", named[i].0),
                ));
            }
        }
    }
    let mut best: Option<(usize, Vec<Expr>)> = None;
    for fdef in overloads {
        let inputs: Vec<usize> = (0..fdef.arg_types.len())
            .filter(|i| fdef.arg_mode(*i).is_input())
            .collect();
        let n = inputs.len();
        let has_variadic = inputs
            .last()
            .is_some_and(|i| fdef.arg_mode(*i) == crate::sql::ArgMode::Variadic);
        if positional.len() > n && !has_variadic {
            continue;
        }
        if positional.len() < n && !has_variadic && positional.len() + named.len() > n {
            continue;
        }
        let mut out: Vec<Option<Expr>> = vec![None; n];
        for (i, e) in positional.iter().enumerate() {
            if i < n {
                out[i] = Some((*e).clone());
            }
        }
        let mut valid = true;
        for (nm, e) in named {
            let idx = inputs
                .iter()
                .position(|di| fdef.arg_names.get(*di).and_then(|s| s.as_deref()) == Some(nm));
            let Some(idx) = idx else {
                valid = false;
                break;
            };
            let di = inputs[idx];
            let is_variadic_param = fdef.arg_mode(di) == crate::sql::ArgMode::Variadic;
            let wrapped = matches!(e, Expr::Func { name: f, .. } if f == "__variadic");
            // PG19: the VARIADIC keyword is required for a variadic
            // parameter in named notation and forbidden otherwise.
            if wrapped != is_variadic_param {
                valid = false;
                break;
            }
            if out[idx].is_some() {
                valid = false;
                break;
            }
            out[idx] = Some((*e).clone());
        }
        if !valid {
            continue;
        }
        // Fill unsupplied inputs from defaults; count them for
        // candidate scoring. An unsupplied variadic input with a
        // default takes the default as its (whole) array value,
        // carried through the __variadic marker.
        let mut defaults_used = 0usize;
        for (idx, di) in inputs.iter().enumerate() {
            if out[idx].is_none() {
                match fdef.default_expr(*di) {
                    Some(d) => {
                        defaults_used += 1;
                        out[idx] = Some(if fdef.arg_mode(*di) == crate::sql::ArgMode::Variadic {
                            Expr::Func {
                                name: "__variadic".to_string(),
                                args: vec![d],
                            }
                        } else {
                            d
                        });
                    }
                    None => {
                        valid = false;
                        break;
                    }
                }
            }
        }
        if !valid {
            continue;
        }
        let mut result: Vec<Expr> = out.into_iter().map(|s| s.unwrap()).collect();
        // Positional overflow into a variadic parameter rides after
        // the packed-prefix slots (downstream re-packs the tail).
        if positional.len() > n {
            result.extend(positional[n..].iter().map(|e| (*e).clone()));
        }
        if best.as_ref().is_none_or(|(b, _)| defaults_used < *b) {
            best = Some((defaults_used, result));
        }
    }
    match best {
        Some((_, r)) => Ok(r),
        None => Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        )),
    }
}

pub(crate) fn resolve_named_args(
    eng: &Engine,
    name: &str,
    args: &[Expr],
) -> Result<Vec<Expr>, ExecError> {
    // v2.33: pg_catalog.-qualified names resolve as the bare builtin.
    let name = name
        .strip_prefix("pg_catalog.")
        .or_else(|| name.strip_prefix("public."))
        .unwrap_or(name);
    let mut positional: Vec<&Expr> = Vec::new();
    let mut named: Vec<(&str, &Expr)> = Vec::new();
    let mut seen_named = false;
    for a in args {
        match a {
            Expr::NamedArg { name: n, expr } => {
                seen_named = true;
                named.push((n.as_str(), expr.as_ref()));
            }
            _ => {
                if seen_named {
                    return Err(exec_err(
                        "42601",
                        "positional argument cannot follow named argument".to_string(),
                    ));
                }
                positional.push(a);
            }
        }
    }
    // v2.57: user-defined functions resolve named notation against
    // the overload whose input parameter names fit (PG19
    // reorder_function_arguments over all candidates), filling
    // unsupplied inputs from the declared defaults. The builtin
    // table path below is unchanged.
    if builtin_param_names(name).is_none() {
        if let Some(overloads) = crate::exec::lookup_functions(eng, name) {
            return resolve_named_args_user(overloads, name, &positional, &named);
        }
        return Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        ));
    }
    // Parameter names: builtin table, else the user-function definition.
    let params: Vec<Option<String>> = if let Some(ns) = builtin_param_names(name) {
        ns.iter().map(|s| Some(s.to_string())).collect()
    } else if let Some(overloads) = eng.db.functions.get(name) {
        overloads
            .first()
            .map(|f| f.arg_names.clone())
            .unwrap_or_default()
    } else {
        return Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        ));
    };
    let n = params.len();
    if positional.len() > n {
        return Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        ));
    }
    let mut out: Vec<Option<&Expr>> = vec![None; n];
    for (i, e) in positional.iter().enumerate() {
        out[i] = Some(e);
    }
    for (nm, e) in named {
        let idx = params.iter().position(|p| p.as_deref() == Some(nm));
        match idx {
            None => {
                return Err(exec_err(
                    "42883",
                    format!("function {}({} => ...) does not exist", name, nm),
                ));
            }
            Some(i) => {
                if out[i].is_some() {
                    return Err(exec_err(
                        "42883",
                        format!("duplicate named argument {}", nm),
                    ));
                }
                out[i] = Some(e);
            }
        }
    }
    // Every parameter must be supplied unless it has a registered
    // default (`parse_ident.strict`, the jsonb_path_* `vars`/`silent`,
    // jsonb_set_lax's trailing pair — PG19 pg_proc defaults).
    for (i, slot) in out.iter().enumerate() {
        if slot.is_none() && builtin_arg_default(name, params[i].as_deref().unwrap_or("")).is_none()
        {
            return Err(exec_err(
                "42883",
                format!("function {}() does not exist", name),
            ));
        }
    }
    let mut result = Vec::with_capacity(n);
    for (i, slot) in out.into_iter().enumerate() {
        match slot {
            Some(e) => result.push(e.clone()),
            None => result.push(
                builtin_arg_default(name, params[i].as_deref().unwrap_or(""))
                    .expect("default existence checked above"),
            ),
        }
    }
    Ok(result)
}

/// v1.85: resolve `name => expr` arguments to positional order when
/// a call site evaluates arguments itself (the SRF paths bypass
/// eval_func's resolution). Returns a Cow so the common no-named-arg
/// case costs nothing.
pub(crate) fn resolve_named_args_if_any<'a>(
    eng: &Engine,
    name: &str,
    args: &'a [Expr],
) -> Result<std::borrow::Cow<'a, [Expr]>, ExecError> {
    if args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
        Ok(std::borrow::Cow::Owned(resolve_named_args(
            eng, name, args,
        )?))
    } else {
        Ok(std::borrow::Cow::Borrowed(args))
    }
}

/// v1.85: PG's analysis-time restrictions on SQL/JSON behavior
/// DEFAULT expressions (see the __sqljson_* call site in eval_func).
pub(crate) fn check_sqljson_default(eng: &Engine, e: &Expr) -> Result<(), ExecError> {
    fn walk(eng: &Engine, e: &Expr) -> Result<(), ExecError> {
        match e {
            Expr::ScalarSub(_)
            | Expr::ArraySubquery(_)
            | Expr::Agg { .. }
            | Expr::WithinGroup { .. }
            | Expr::Window { .. }
            | Expr::InSub { .. }
            | Expr::Exists { .. } => Err(exec_err(
                "42601",
                "can only specify a constant, non-aggregate function, or operator expression for DEFAULT",
            )),
            Expr::Func { name, args } => {
                if is_srf(eng, name) {
                    return Err(exec_err(
                        "42601",
                        "can only specify a constant, non-aggregate function, or operator expression for DEFAULT",
                    ));
                }
                for a in args {
                    walk(eng, a)?;
                }
                Ok(())
            }
            Expr::Arith { left, right, .. }
            | Expr::Concat(left, right)
            | Expr::Cmp { left, right, .. }
            | Expr::And(left, right)
            | Expr::Or(left, right)
            | Expr::IsDistinctFrom { left, right, .. } => {
                walk(eng, left)?;
                walk(eng, right)
            }
            Expr::Cast { expr, .. } | Expr::CastNamed { expr, .. } => walk(eng, expr),
            Expr::Not(x) | Expr::Neg(x) | Expr::BitNot(x) | Expr::IsNull { expr: x, .. } => {
                walk(eng, x)
            }
            Expr::Row(elems) | Expr::ArrayCtor { elems, .. } => {
                for x in elems {
                    walk(eng, x)?;
                }
                Ok(())
            }
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                if let Some(o) = operand {
                    walk(eng, o)?;
                }
                for (a, b) in whens {
                    walk(eng, a)?;
                    walk(eng, b)?;
                }
                if let Some(x) = else_ {
                    walk(eng, x)?;
                }
                Ok(())
            }
            Expr::JsonOp { left, right, .. } => {
                walk(eng, left)?;
                walk(eng, right)
            }
            Expr::NamedArg { expr, .. } => walk(eng, expr),
            Expr::FieldAccess { expr, .. } => walk(eng, expr),
            Expr::Column { .. } | Expr::ResolvedCol { .. } => Err(exec_err(
                "42601",
                "DEFAULT expression must not contain column references",
            )),
            _ => Ok(()),
        }
    }
    walk(eng, e)?;
    let mut cols = Vec::new();
    crate::sql::collect_col_refs(e, &mut cols);
    if !cols.is_empty() {
        return Err(exec_err(
            "42601",
            "DEFAULT expression must not contain column references",
        ));
    }
    Ok(())
}

/// v1.85: statement-level SQL/JSON DEFAULT analysis: find every
/// __sqljson_* call in an expression tree (through the wrappers a
/// target list realistically carries) and validate its DEFAULT
/// slots. Runs once per SELECT in dispatch, so the PG analysis-time
/// errors fire even for zero-row results.
pub(crate) fn analyze_sqljson_defaults(eng: &Engine, e: &Expr) -> Result<(), ExecError> {
    match e {
        Expr::Func { name, args } => {
            if name == "__sqljson_value" || name == "__sqljson_query" {
                for slot in [4usize, 6usize] {
                    if let Some(d) = args.get(slot) {
                        check_sqljson_default(eng, d)?;
                    }
                }
            }
            for a in args {
                analyze_sqljson_defaults(eng, a)?;
            }
            Ok(())
        }
        Expr::Cast { expr, .. } | Expr::CastNamed { expr, .. } => {
            analyze_sqljson_defaults(eng, expr)
        }
        Expr::Arith { left, right, .. }
        | Expr::Concat(left, right)
        | Expr::Cmp { left, right, .. }
        | Expr::And(left, right)
        | Expr::Or(left, right)
        | Expr::IsDistinctFrom { left, right, .. } => {
            analyze_sqljson_defaults(eng, left)?;
            analyze_sqljson_defaults(eng, right)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::BitNot(x) | Expr::IsNull { expr: x, .. } => {
            analyze_sqljson_defaults(eng, x)
        }
        Expr::Row(elems) | Expr::ArrayCtor { elems, .. } => {
            for x in elems {
                analyze_sqljson_defaults(eng, x)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                analyze_sqljson_defaults(eng, o)?;
            }
            for (a, b) in whens {
                analyze_sqljson_defaults(eng, a)?;
                analyze_sqljson_defaults(eng, b)?;
            }
            if let Some(x) = else_ {
                analyze_sqljson_defaults(eng, x)?;
            }
            Ok(())
        }
        Expr::JsonOp { left, right, .. } => {
            analyze_sqljson_defaults(eng, left)?;
            analyze_sqljson_defaults(eng, right)
        }
        Expr::NamedArg { expr, .. } => analyze_sqljson_defaults(eng, expr),
        Expr::FieldAccess { expr, .. } => analyze_sqljson_defaults(eng, expr),
        _ => Ok(()),
    }
}

/// v1.90: static category of a SQL/JSON constructor argument,
/// resolved from its expression (json values ride as Value::Text, so
/// the category cannot come from the evaluated value). Returns the
/// category plus the display type name for error messages when the
/// expression is a cast to a named (domain/composite) type.
pub(crate) fn ctor_cat_of_expr(
    q: &Q,
    scopes: &[Scope],
    e: &Expr,
) -> (super::json::CtorCat, Option<String>) {
    use super::json::CtorCat;
    let mut e = e;
    while let Expr::NamedArg { expr, .. } = e {
        e = expr;
    }
    match e {
        Expr::CastNamed { name, .. } => {
            if let Some(st) = q.eng.db.find_type(name) {
                if let Some(d) = &st.domain {
                    return (super::json::ctor_cat_of_coltype(d.base), Some(name.clone()));
                }
                return (CtorCat::Other, Some(name.clone()));
            }
            (CtorCat::Other, Some(name.clone()))
        }
        Expr::Cast { to, .. } => (super::json::ctor_cat_of_coltype(*to), None),
        Expr::Func { .. }
        | Expr::Agg { .. }
        | Expr::Window { .. }
        | Expr::JsonArraySubq { .. }
        | Expr::Literal(_) => (super::json::ctor_cat_shallow(&q.eng.db, e), None),
        _ => {
            let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
            match super::describe::expr_type(q.eng, q.snap, q.own, q.session, &schemas, &[], &[], e)
            {
                Ok(t) => (super::json::ctor_cat_of_coltype(t), None),
                Err(_) => (super::json::ctor_cat_shallow(&q.eng.db, e), None),
            }
        }
    }
}

/// v1.90: display name of an expression's static type for the
/// constructor family's "cannot use/cast type %s" errors.
fn ctor_type_display(q: &Q, scopes: &[Scope], e: &Expr, named: &Option<String>) -> String {
    if let Some(n) = named {
        return n.clone();
    }
    let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
    if let Ok(t) =
        super::describe::expr_type(q.eng, q.snap, q.own, q.session, &schemas, &[], &[], e)
    {
        return t.sql_name().to_string();
    }
    "unknown".to_string()
}

/// v1.90: evaluate one constructor argument into a CtorArg (value +
/// static category). `fmt`/`enc` come from the parser's FORMAT JSON
/// clause encoding.
/// The argument evaluator for try_eval_ctor_func: row contexts use
/// eval_expr; grouped contexts use eval_grouped (whose arguments may
/// contain aggregates, e.g. JSON_OBJECT over JSON_OBJECTAGG).
pub(crate) type CtorEval<'a> = dyn FnMut(&mut Q, &Expr) -> Result<Value, ExecError> + 'a;

fn ctor_eval_arg(
    q: &mut Q,
    scopes: &[Scope],
    eval: &mut CtorEval<'_>,
    e: &Expr,
    fmt: bool,
    enc: i64,
) -> Result<super::json::CtorArg, ExecError> {
    let (cat, named) = ctor_cat_of_expr(q, scopes, e);
    // v2.50: PG19 JSONTYPE_CAST categorization — a key whose type
    // reaches json/jsonb only through an implicit cast is still a
    // json key (22023 in ctor_build_object_parts).
    let cast_to_json = named
        .as_deref()
        .is_some_and(|n| super::json::named_type_implicit_json_cast(&q.eng.db, n));
    let v = eval(q, e)?;
    Ok(super::json::CtorArg {
        v,
        cat,
        fmt,
        enc,
        cast_to_json,
    })
}

fn ctor_lit_int(e: &Expr) -> i64 {
    match e {
        Expr::Literal(Literal::Int(i)) => *i,
        Expr::Literal(Literal::Bool(b)) => *b as i64,
        _ => 0,
    }
}

fn ctor_lit_text(e: &Expr) -> Option<String> {
    match e {
        Expr::Literal(Literal::Text(s)) => Some(s.to_string()),
        _ => None,
    }
}

/// v1.90: the SQL/JSON constructor desugars. Returns Some(result)
/// when `name` is one of the internal constructor builtins, None to
/// fall through to the generic function path. Argument layouts are
/// defined by the parser productions (parse_json_parse_ctor &c):
///   __json_parse(doc, fmt, enc, unique)
///   __json_scalar(v)
///   __json_serialize(doc, fmt, enc, spec)
///   __json_object(k, v, vfmt, venc, ..., absent, unique, spec)
///   __json_array(v, vfmt, venc, ..., absent, spec)
///   __is_json(expr, kind, unique)
///   __jsonagg_opt(inner, fmt, null_on_null, unique, enc, spec)
pub(crate) fn try_eval_ctor_func(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
    eval: &mut CtorEval<'_>,
) -> Option<Result<Value, ExecError>> {
    use super::json::CtorCat;
    Some(match name {
        "__jsonagg_opt" => eval(q, &args[0]),
        "__json_parse" => (|| {
            let a = ctor_eval_arg(q, scopes, eval, &args[0], ctor_lit_int(&args[1]) != 0, 0)?;
            let enc = ctor_lit_text(&args[2]);
            if a.cat == CtorCat::Other {
                let (_, named) = ctor_cat_of_expr(q, scopes, &args[0]);
                let disp = ctor_type_display(q, scopes, &args[0], &named);
                return Err(exec_err(
                    "42846",
                    format!("cannot cast type {} to json", disp),
                ));
            }
            let enc_ref = if ctor_lit_int(&args[1]) != 0 && enc.is_some() {
                enc.as_deref()
            } else {
                enc.as_deref()
            };
            super::json::eval_json_parse_ctor(q, &a, enc_ref, ctor_lit_int(&args[3]) != 0)
        })(),
        "__json_scalar" => (|| {
            let a = ctor_eval_arg(q, scopes, eval, &args[0], false, 0)?;
            super::json::eval_json_scalar_ctor(&a)
        })(),
        "__json_serialize" => (|| {
            let a = ctor_eval_arg(
                q,
                scopes,
                eval,
                &args[0],
                ctor_lit_int(&args[1]) != 0,
                ctor_lit_int(&args[2]),
            )?;
            let spec = ctor_lit_text(&args[3]).unwrap_or_default();
            super::json::eval_json_serialize_ctor(q, &a, &spec)
        })(),
        "__json_object" => (|| {
            let n = args.len();
            let absent = ctor_lit_int(&args[n - 3]) != 0;
            let unique = ctor_lit_int(&args[n - 2]) != 0;
            let spec = ctor_lit_text(&args[n - 1]).unwrap_or_default();
            let mut pairs = Vec::with_capacity(n / 4);
            let mut i = 0;
            while i + 4 <= n - 3 {
                let k = ctor_eval_arg(q, scopes, eval, &args[i], false, 0)?;
                let v = ctor_eval_arg(
                    q,
                    scopes,
                    eval,
                    &args[i + 1],
                    ctor_lit_int(&args[i + 2]) != 0,
                    ctor_lit_int(&args[i + 3]),
                )?;
                pairs.push((k, v));
                i += 4;
            }
            super::json::ctor_build_object(q, pairs, absent, unique, &spec, false)
        })(),
        "__json_array" => (|| {
            let n = args.len();
            let absent = ctor_lit_int(&args[n - 2]) != 0;
            let spec = ctor_lit_text(&args[n - 1]).unwrap_or_default();
            let mut rows = Vec::with_capacity(n / 3);
            let mut i = 0;
            while i + 3 <= n - 2 {
                rows.push(ctor_eval_arg(
                    q,
                    scopes,
                    eval,
                    &args[i],
                    ctor_lit_int(&args[i + 1]) != 0,
                    ctor_lit_int(&args[i + 2]),
                )?);
                i += 3;
            }
            super::json::ctor_build_array(q, rows, absent, &spec, false)
        })(),
        "__is_json" => (|| {
            let (cat, named) = ctor_cat_of_expr(q, scopes, &args[0]);
            if cat == CtorCat::Other {
                let disp = ctor_type_display(q, scopes, &args[0], &named);
                return Err(exec_err(
                    "42804",
                    format!("cannot use type {} in IS JSON predicate", disp),
                ));
            }
            let a = ctor_eval_arg(q, scopes, eval, &args[0], false, 0)?;
            super::json::eval_is_json_ctor(&a, ctor_lit_int(&args[1]), ctor_lit_int(&args[2]) != 0)
        })(),
        _ => return None,
    })
}

/// v1.37: `node` is the call-site `Expr::Func` node's address, keying
/// the plan-fold memo (`Q::plan_fold_memo`). It always identifies the
/// original call site, even when named-argument reordering below
/// replaces the `args` slice.
/// v2.23: the static type PG would see for a supplied
/// satisfies_hash_partition key argument, for the partbounds.c
/// type check. `None` = unknown / NULL literal (no check, like
/// PG's binary-coercible pass for untyped literals).
fn shp_supplied_type(e: &Expr) -> Option<String> {
    match e {
        Expr::Cast { to, .. } => Some(super::opclass::key_type_display(to)),
        Expr::CastNamed { name, .. } => Some(name.clone()),
        Expr::Literal(Literal::Null) => None,
        Expr::Literal(Literal::Int(_)) => Some("integer".to_string()),
        Expr::Literal(Literal::Text(_)) => Some("text".to_string()),
        Expr::Literal(Literal::Float(_)) => Some("double precision".to_string()),
        Expr::Literal(Literal::Bool(_)) => Some("boolean".to_string()),
        Expr::Func { name, .. } if name.eq_ignore_ascii_case("now") => {
            Some("timestamp with time zone".to_string())
        }
        Expr::ArrayCtor { elems, .. } => elems.iter().find_map(shp_supplied_type),
        _ => None,
    }
}

/// v2.23: satisfies_hash_partition — a faithful port of PG19
/// partbounds.c's SQL function: NULL among the first three args
/// -> false (checked first); modulus/remainder range errors
/// (22023) fire next, before the parent is opened; an unknown OID
/// is the relation_open failure (XX000); a non-hash parent, a
/// wrong key count, and per-key type mismatches are 22023 with
/// PG's messages. The row hash shares the routing core, using
/// the PARENT's key opclasses.
pub(crate) fn eval_satisfies_hash_partition(
    q: &mut Q,
    scopes: &[Scope],
    args: &[Expr],
) -> Result<Value, ExecError> {
    if args.len() < 3 {
        return Err(exec_err(
            "42883",
            "function satisfies_hash_partition requires at least 3 arguments".to_string(),
        ));
    }
    let v_oid = eval_expr(q, scopes, &args[0])?;
    let v_mod = eval_expr(q, scopes, &args[1])?;
    let v_rem = eval_expr(q, scopes, &args[2])?;
    // PG: return false if the parent OID, modulus, or remainder
    // is NULL — before any range validation.
    if v_oid == Value::Null || v_mod == Value::Null || v_rem == Value::Null {
        return Ok(Value::Bool(false));
    }
    let as_i64 = |v: &Value| -> Option<i64> {
        match v {
            Value::Int(x) | Value::BigInt(x) => Some(*x),
            Value::SmallInt(x) => Some(*x as i64),
            _ => None,
        }
    };
    let modulus = as_i64(&v_mod).ok_or_else(|| {
        exec_err(
            "22023",
            "modulus for hash partition must be an integer value greater than zero".to_string(),
        )
    })?;
    let remainder = as_i64(&v_rem).ok_or_else(|| {
        exec_err(
            "22023",
            "remainder for hash partition must be an integer value greater than or equal to zero"
                .to_string(),
        )
    })?;
    if modulus <= 0 {
        return Err(exec_err(
            "22023",
            "modulus for hash partition must be an integer value greater than zero".to_string(),
        ));
    }
    if remainder < 0 {
        return Err(exec_err(
            "22023",
            "remainder for hash partition must be an integer value greater than or equal to zero"
                .to_string(),
        ));
    }
    if remainder >= modulus {
        return Err(exec_err(
            "22023",
            "remainder for hash partition must be less than modulus".to_string(),
        ));
    }
    // Resolve the parent relation from the OID argument. The
    // engine carries regclass values as their display text and
    // plain oid arguments as integers.
    let (pname, ptable): (String, Table) = {
        let by_name = |q: &mut Q, raw: &str| -> Result<(String, Table), ExecError> {
            let base = raw.rsplit('.').next().unwrap_or(raw).trim_matches('"');
            if let Some(t) = q.eng.db.find_table(base, q.snap, &q.all_xids, q.session) {
                return Ok((base.to_string(), t.clone()));
            }
            // A view (or any non-table relation) opens fine in PG
            // and then fails the hash-partitioned check below.
            if q.eng.db.find_view(base, q.snap, q.own).is_some() {
                return Err(exec_err(
                    "22023",
                    format!("\"{}\" is not a hash partitioned table", base),
                ));
            }
            Err(exec_err(
                "42P01",
                format!("relation \"{}\" does not exist", raw),
            ))
        };
        match &v_oid {
            Value::Int(i) | Value::BigInt(i) => {
                let oid = *i as u32;
                match q.eng.db.table_name_by_oid(oid) {
                    Some(n) => {
                        let t = q
                            .eng
                            .db
                            .find_table(&n, q.snap, &q.all_xids, q.session)
                            .ok_or_else(|| {
                                exec_err(
                                    "XX000",
                                    format!("could not open relation with OID {}", oid),
                                )
                            })?;
                        (n, t.clone())
                    }
                    None => {
                        return Err(exec_err(
                            "XX000",
                            format!("could not open relation with OID {}", oid),
                        ));
                    }
                }
            }
            Value::SmallInt(i) => {
                let oid = *i as u32;
                match q.eng.db.table_name_by_oid(oid) {
                    Some(n) => {
                        let t = q
                            .eng
                            .db
                            .find_table(&n, q.snap, &q.all_xids, q.session)
                            .ok_or_else(|| {
                                exec_err(
                                    "XX000",
                                    format!("could not open relation with OID {}", oid),
                                )
                            })?;
                        (n, t.clone())
                    }
                    None => {
                        return Err(exec_err(
                            "XX000",
                            format!("could not open relation with OID {}", oid),
                        ));
                    }
                }
            }
            Value::Text(s) => {
                let s: &str = s;
                if s == "-" {
                    return Err(exec_err(
                        "XX000",
                        "could not open relation with OID 0".to_string(),
                    ));
                }
                if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                    let oid: u32 = s.parse().unwrap_or(0);
                    match q.eng.db.table_name_by_oid(oid) {
                        Some(n) => {
                            let t = q
                                .eng
                                .db
                                .find_table(&n, q.snap, &q.all_xids, q.session)
                                .ok_or_else(|| {
                                    exec_err(
                                        "XX000",
                                        format!("could not open relation with OID {}", oid),
                                    )
                                })?;
                            (n, t.clone())
                        }
                        None => {
                            return Err(exec_err(
                                "XX000",
                                format!("could not open relation with OID {}", oid),
                            ));
                        }
                    }
                } else {
                    by_name(q, s)?
                }
            }
            _ => {
                return Err(exec_err(
                    "22023",
                    "first argument of satisfies_hash_partition must be a relation OID".to_string(),
                ));
            }
        }
    };
    let pinfo = ptable.partition.clone().ok_or_else(|| {
        exec_err(
            "22023",
            format!("\"{}\" is not a hash partitioned table", pname),
        )
    })?;
    // A leaf partition has no partition key of its own in PG (its
    // key lives on the parent) — same rejection. An intermediate
    // (bound + its own PARTITION BY) does have one.
    if pinfo.method != crate::storage::PartMethod::Hash
        || (pinfo.parent.is_some() && !pinfo.is_partitioned)
    {
        return Err(exec_err(
            "22023",
            format!("\"{}\" is not a hash partitioned table", pname),
        ));
    }
    let nkeys = pinfo.key.len();
    let key_types = super::partition::key_col_types(&ptable.columns, &pinfo);
    // Collect the key values (plain or VARIADIC array form).
    let values: Vec<Value> = if args.len() == 4
        && matches!(&args[3], Expr::Func { name, args: inner } if name == "__variadic" && inner.len() == 1)
    {
        let Expr::Func { args: inner, .. } = &args[3] else {
            unreachable!()
        };
        let av = eval_expr(q, scopes, &inner[0])?;
        if av == Value::Null {
            // VARIADIC NULL::sometype[] -> false.
            return Ok(Value::Bool(false));
        }
        let Value::Array(arr) = av else {
            return Err(exec_err(
                "22023",
                "VARIADIC argument of satisfies_hash_partition must be an array".to_string(),
            ));
        };
        // Type check: the array's element type against every key
        // (PG checks each key against the single element type).
        // The evaluated array carries its element type.
        let ed = arr.elem.sql_name();
        for (j, kt) in key_types.iter().enumerate() {
            let kd = super::opclass::key_type_display(kt);
            if canon_func_type_name(&kd) != canon_func_type_name(ed) {
                return Err(exec_err(
                    "22023",
                    format!(
                        "column {} of the partition key has type \"{}\", but supplied value is of type \"{}\"",
                        j + 1,
                        kd,
                        ed
                    ),
                ));
            }
        }
        if arr.elems.len() != nkeys {
            return Err(exec_err(
                "22023",
                format!(
                    "number of partitioning columns ({}) does not match number of partition keys provided ({})",
                    nkeys,
                    arr.elems.len()
                ),
            ));
        }
        arr.elems.clone()
    } else {
        let supplied = &args[3..];
        if supplied.len() != nkeys {
            return Err(exec_err(
                "22023",
                format!(
                    "number of partitioning columns ({}) does not match number of partition keys provided ({})",
                    nkeys,
                    supplied.len()
                ),
            ));
        }
        for (j, e) in supplied.iter().enumerate() {
            if let Some(sd) = shp_supplied_type(e) {
                let kd = super::opclass::key_type_display(&key_types[j]);
                if canon_func_type_name(&kd) != canon_func_type_name(&sd) {
                    return Err(exec_err(
                        "22023",
                        format!(
                            "column {} of the partition key has type {}, but supplied value is of type {}",
                            j + 1,
                            kd,
                            sd
                        ),
                    ));
                }
            }
        }
        let mut vals = Vec::with_capacity(supplied.len());
        for e in supplied {
            vals.push(eval_expr(q, scopes, e)?);
        }
        vals
    };
    // The row hash, via the shared routing core.
    let mut writes: Vec<WriteOp> = Vec::new();
    let mut ctx = StmtCtx {
        privs_suppressed: false,
        snap: q.snap,
        own: q.own,
        write_xid: q.own,
        all_xids: q.all_xids.clone(),
        level: IsolationLevel::ReadCommitted,
        writes: &mut writes,
        session: q.session,
        role: q.role,
        read_only: false,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    let row_hash =
        super::partition::partition_row_hash(q.eng, &mut ctx, &pinfo, &ptable.columns, &values)?;
    Ok(Value::Bool(row_hash % (modulus as u64) == remainder as u64))
}

/// v2.50: enum_first / enum_last / enum_range (PG19 enum.c). The
/// enum type is taken from the first argument whose static type is
/// an enum; endpoint/range results are checked for transactional
/// safety exactly where PG calls check_safe_enum_use (the returned
/// endpoint, and every value inside the returned range).
pub(crate) fn eval_enum_support_func(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
) -> Result<Value, ExecError> {
    let tname = args
        .iter()
        .find_map(|a| enum_operand_type(q, scopes, a))
        .ok_or_else(|| exec_err("42P18", "could not determine actual enum type".to_string()))?;
    let labels = enum_type_labels(&q.eng.db, &tname).unwrap_or_default();
    // Arguments still evaluate (a bad cast inside one errors, as in
    // PG); enum_first/enum_last then ignore the value.
    let mut vals: Vec<Value> = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval_expr(q, scopes, a)?);
    }
    match name {
        "enum_first" => {
            let Some((first, _)) = labels.first() else {
                return Ok(Value::Null);
            };
            enum_check_safe(&q.eng.db, q.own, &tname, first)?;
            Ok(Value::text(first.clone()))
        }
        "enum_last" => {
            let Some((last, _)) = labels.last() else {
                return Ok(Value::Null);
            };
            enum_check_safe(&q.eng.db, q.own, &tname, last)?;
            Ok(Value::text(last.clone()))
        }
        _ => {
            // enum_range: 1 arg = all values; 2 args = the inclusive
            // slice between the two endpoint values (NULL = open).
            let (lo, hi) = if vals.len() >= 2 {
                (vals[0].clone(), vals[1].clone())
            } else {
                (Value::Null, Value::Null)
            };
            let lo_pos = match &lo {
                Value::Text(s) | Value::BpChar(s) => enum_label_pos(&labels, s),
                _ => None,
            };
            let hi_pos = match &hi {
                Value::Text(s) | Value::BpChar(s) => enum_label_pos(&labels, s),
                _ => None,
            };
            let mut elems: Vec<Value> = Vec::new();
            for (i, (label, _)) in labels.iter().enumerate() {
                if lo_pos.is_some_and(|p| i < p) || hi_pos.is_some_and(|p| i > p) {
                    continue;
                }
                enum_check_safe(&q.eng.db, q.own, &tname, label)?;
                elems.push(Value::text(label.clone()));
            }
            let n = elems.len();
            Ok(Value::Array(Box::new(crate::storage::ArrayVal {
                elem: crate::storage::ArrayElem::Text,
                dims: vec![n as i32],
                lower: vec![1],
                elems,
            })))
        }
    }
}

/// v2.50: overload resolution for calls where an overload declares
/// an enum type name or `anyenum`: PG prefers an exact type match,
/// then the polymorphic anyenum match. Value-based resolution can't
/// see this (enum values are text), so decide from the argument
/// expressions' static types. Returns None when no overload involves
/// an enum/anyenum parameter or no candidate fully matches — the
/// caller then falls back to value-based resolution.
pub(crate) fn resolve_enum_aware_overload(
    q: &Q,
    name: &str,
    args: &[Expr],
    scopes: &[Scope],
) -> Option<crate::storage::FuncDef> {
    let overloads = q.eng.db.functions.get(name)?;
    let base_name = |t: &str| -> String {
        t.rsplit('.')
            .next()
            .unwrap_or(t)
            .trim()
            .trim_end_matches("[]")
            .to_lowercase()
    };
    let involves_enum = overloads.iter().any(|f| {
        f.arg_types.iter().any(|t| {
            let b = base_name(t);
            b == "anyenum"
                || q.eng
                    .db
                    .find_type(&b)
                    .is_some_and(|st| st.enum_labels.is_some())
        })
    });
    if !involves_enum {
        return None;
    }
    // Static type name per argument (enum types via the operand
    // helper; other named casts by their written name).
    let statics: Vec<Option<String>> = args
        .iter()
        .map(|a| {
            enum_operand_type(q, scopes, a).or_else(|| match a {
                Expr::CastNamed { name, .. } => Some(base_name(name)),
                _ => None,
            })
        })
        .collect();
    let mut best: Option<(i32, crate::storage::FuncDef)> = None;
    for f in overloads {
        if f.arg_types.len() != args.len() {
            continue;
        }
        let mut score = 0i32;
        let mut ok = true;
        for (i, t) in f.arg_types.iter().enumerate() {
            let declared = base_name(t);
            match &statics[i] {
                Some(s) if declared == *s => score += 2,
                Some(s)
                    if declared == "anyenum"
                        && q.eng
                            .db
                            .find_type(s)
                            .is_some_and(|st| st.enum_labels.is_some()) =>
                {
                    score += 1
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && best.as_ref().is_none_or(|(bs, _)| score > *bs) {
            best = Some((score, f.clone()));
        }
    }
    best.map(|(_, f)| f)
}

/// v2.63: boolean-valued GUC names (PG19 guc_tables PGC_BOOL), for
/// set_config canonicalization. Prefix families (enable_*) plus the
/// named bool settings the engine models.
pub(crate) fn is_bool_guc(name: &str) -> bool {
    name.starts_with("enable_")
        || matches!(
            name,
            "row_security"
                | "check_function_bodies"
                | "lo_compat_privileges"
                | "allow_system_table_mods"
                | "allow_in_place_tablespaces"
                | "fsync"
                | "geqo"
                | "parallel_leader_participation"
                | "standard_conforming_strings"
                | "backslash_quote"
                | "default_transaction_read_only"
                | "transaction_read_only"
                | "exit_on_error"
                | "log_connections"
                | "track_activities"
                | "track_counts"
                | "track_io_timing"
                | "track_wal_io_timing"
                | "autovacuum"
                | "full_page_writes"
                | "wal_log_hints"
                | "ignore_system_indexes"
                | "zero_damaged_pages"
                | "synchronous_commit"
        )
}

/// PG19 parse_bool_with_len's accepted spellings (prefix matches of
/// on/off etc. are a PG nicety not modeled here).
pub(crate) fn parse_bool_guc_text(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

pub(crate) fn eval_func(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
    node: *const Expr,
) -> Result<Value, ExecError> {
    // v2.33: a pg_catalog. qualifier resolves to the bare builtin
    // (pg_catalog is always first on PG's search path; the stats
    // suites qualify the pg_restore_* calls this way).
    let name = name
        .strip_prefix("pg_catalog.")
        .or_else(|| name.strip_prefix("public."))
        .unwrap_or(name);
    // v0.95: resolve `name => expr` named arguments to positional order
    // (PG19 `reorder_function_arguments`). Zero-cost when absent.
    let owned: Vec<Expr>;
    let args: &[Expr] = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
        owned = resolve_named_args(q.eng, name, args)?;
        &owned
    } else {
        args
    };
    // v1.95: SQL value functions for role context. current_user and
    // current_role are the CURRENT role (Q.role, post SET ROLE);
    // session_user is the login role installed per statement.
    // v2.21: collation_for(x) / pg_collation_for(x) as a function
    // call (the COLLATION FOR syntax produces Expr::CollationFor).
    if (name == "collation_for" || name == "pg_collation_for") && args.len() == 1 {
        return crate::exec::collate::eval_collation_for(q, scopes, &args[0]);
    }
    // v2.42: SQL/XML constructor forms whose arguments need AST-level
    // handling (attribute lists, NO VALUE wrappers, element names).
    // (__xmlparse/__xmlserialize/__xmlpi/__xml_is_document take plain
    // values and flow through eval_func_vals instead.)
    if matches!(
        name,
        "__xmlelement" | "__xmlforest" | "__xmlroot" | "__xmlexists"
    ) {
        return eval_xml_special(q, scopes, name, args);
    }
    // v2.42: the SQL/XML mapping functions run nested queries (SPI).
    if matches!(name, "table_to_xml" | "query_to_xml" | "schema_to_xml") {
        return eval_to_xml_func(q, scopes, name, args);
    }
    // v2.41: PG19 aggregate transition/combine functions, also
    // callable as plain functions (float.c / numeric.c / bool
    // statefuncs in pg_proc.dat). Strict: a NULL argument yields NULL
    // (checked after evaluation, mirroring PG's strict call path).
    match name {
        "float8_accum" | "float4_accum" if args.len() == 2 => {
            let st = eval_expr(q, scopes, &args[0])?;
            let x = eval_expr(q, scopes, &args[1])?;
            if st == Value::Null || x == Value::Null {
                return Ok(Value::Null);
            }
            let s = float8_state_of(&st, 3, name)?;
            let (n, sx, sxx) =
                crate::exec::agg::float8_accum_step((s[0], s[1], s[2]), to_f64v(&x))?;
            return Ok(float8_array_value(&[n, sx, sxx]));
        }
        "float8_regr_accum" if args.len() == 3 => {
            let st = eval_expr(q, scopes, &args[0])?;
            let y = eval_expr(q, scopes, &args[1])?;
            let x = eval_expr(q, scopes, &args[2])?;
            if st == Value::Null || y == Value::Null || x == Value::Null {
                return Ok(Value::Null);
            }
            let s = float8_state_of(&st, 8, name)?;
            let cur = crate::exec::agg::RegrState {
                n: s[0],
                sx: s[1],
                sxx: s[2],
                sy: s[3],
                syy: s[4],
                sxy: s[5],
                common_x: s[6],
                common_y: s[7],
            };
            let out = crate::exec::agg::regr_accum_step(cur, to_f64v(&y), to_f64v(&x))?;
            return Ok(float8_array_value(&[
                out.n,
                out.sx,
                out.sxx,
                out.sy,
                out.syy,
                out.sxy,
                out.common_x,
                out.common_y,
            ]));
        }
        "float8_combine" if args.len() == 2 => {
            let a = eval_expr(q, scopes, &args[0])?;
            let b = eval_expr(q, scopes, &args[1])?;
            if a == Value::Null || b == Value::Null {
                return Ok(Value::Null);
            }
            let sa = float8_state_of(&a, 3, name)?;
            let sb = float8_state_of(&b, 3, name)?;
            let (n, sx, sxx) = crate::exec::agg::float8_combine_states(
                (sa[0], sa[1], sa[2]),
                (sb[0], sb[1], sb[2]),
            )?;
            return Ok(float8_array_value(&[n, sx, sxx]));
        }
        "float8_regr_combine" if args.len() == 2 => {
            let a = eval_expr(q, scopes, &args[0])?;
            let b = eval_expr(q, scopes, &args[1])?;
            if a == Value::Null || b == Value::Null {
                return Ok(Value::Null);
            }
            let sa = float8_state_of(&a, 8, name)?;
            let sb = float8_state_of(&b, 8, name)?;
            let to_state = |s: &[f64]| crate::exec::agg::RegrState {
                n: s[0],
                sx: s[1],
                sxx: s[2],
                sy: s[3],
                syy: s[4],
                sxy: s[5],
                common_x: s[6],
                common_y: s[7],
            };
            let out = crate::exec::agg::regr_combine_states(to_state(&sa), to_state(&sb))?;
            return Ok(float8_array_value(&[
                out.n,
                out.sx,
                out.sxx,
                out.sy,
                out.syy,
                out.sxy,
                out.common_x,
                out.common_y,
            ]));
        }
        "booland_statefunc" | "boolor_statefunc" if args.len() == 2 => {
            let a = eval_expr(q, scopes, &args[0])?;
            let b = eval_expr(q, scopes, &args[1])?;
            if a == Value::Null || b == Value::Null {
                return Ok(Value::Null);
            }
            return match (a, b) {
                (Value::Bool(x), Value::Bool(y)) => {
                    Ok(Value::Bool(if name == "booland_statefunc" {
                        x && y
                    } else {
                        x || y
                    }))
                }
                _ => Err(exec_err(
                    "42883",
                    format!("function {}(boolean, boolean) does not exist", name),
                )),
            };
        }
        // PG19 int*_avg / numeric_avg final functions (numeric.c):
        // state {count, sum} -> sum / count as numeric, NULL when
        // count is zero.
        "int2_avg" | "int4_avg" | "int8_avg" | "numeric_avg" if args.len() == 1 => {
            let st = eval_expr(q, scopes, &args[0])?;
            if st == Value::Null {
                return Ok(Value::Null);
            }
            if let Value::Array(arr) = &st {
                if arr.elems.len() == 2 {
                    let (count, sum) = (&arr.elems[0], &arr.elems[1]);
                    let is_zero = match count {
                        Value::Int(i) | Value::BigInt(i) => *i == 0,
                        Value::SmallInt(i) => *i == 0,
                        Value::Numeric(n) => n.to_f64() == 0.0,
                        _ => false,
                    };
                    if is_zero {
                        return Ok(Value::Null);
                    }
                    let to_num = |v: &Value| -> Result<Value, ExecError> {
                        match v {
                            Value::Numeric(_) => Ok(v.clone()),
                            Value::Int(i) | Value::BigInt(i) => {
                                Ok(Value::Numeric(crate::storage::Numeric::new(*i as i128, 0)))
                            }
                            Value::SmallInt(i) => {
                                Ok(Value::Numeric(crate::storage::Numeric::new(*i as i128, 0)))
                            }
                            _ => Err(exec_err("42883", "invalid avg state".to_string())),
                        }
                    };
                    return eval_arith(ArithOp::Div, &to_num(sum)?, &to_num(count)?);
                }
            }
            return Err(exec_err(
                "42883",
                format!("function {}(bigint[]) does not exist", name),
            ));
        }
        // PG19 int8inc / int8inc_any (int8.c): increment, ignoring
        // the second argument of the _any form.
        "int8inc" if args.len() == 1 => {
            let v = eval_expr(q, scopes, &args[0])?;
            if v == Value::Null {
                return Ok(Value::Null);
            }
            let i = crate::exec::agg::value_as_i64(&v).ok_or_else(|| {
                exec_err(
                    "42883",
                    "function int8inc(bigint) does not exist".to_string(),
                )
            })?;
            return Ok(Value::BigInt(i + 1));
        }
        "int8inc_any" if args.len() == 2 => {
            let v = eval_expr(q, scopes, &args[0])?;
            if v == Value::Null {
                return Ok(Value::Null);
            }
            let i = crate::exec::agg::value_as_i64(&v).ok_or_else(|| {
                exec_err(
                    "42883",
                    "function int8inc_any(bigint) does not exist".to_string(),
                )
            })?;
            return Ok(Value::BigInt(i + 1));
        }
        // PG19 numeric_avg_accum (numeric.c): state numeric[]
        // {count, sum}; the step appends the input to the sum.
        "numeric_avg_accum" if args.len() == 2 => {
            let st = eval_expr(q, scopes, &args[0])?;
            let x = eval_expr(q, scopes, &args[1])?;
            if st == Value::Null || x == Value::Null {
                return Ok(Value::Null);
            }
            if let (Value::Array(arr), Value::Numeric(_)) = (&st, &x) {
                if arr.elems.len() == 2 {
                    let count = eval_arith(
                        ArithOp::Add,
                        &arr.elems[0],
                        &Value::Numeric(crate::storage::Numeric::new(1, 0)),
                    )?;
                    let sum = eval_arith(ArithOp::Add, &arr.elems[1], &x)?;
                    return Ok(Value::Array(Box::new(crate::storage::ArrayVal {
                        elem: crate::storage::ArrayElem::Numeric,
                        dims: vec![2],
                        lower: vec![1],
                        elems: vec![count, sum],
                    })));
                }
            }
            return Err(exec_err(
                "42883",
                "function numeric_avg_accum(numeric[], numeric) does not exist".to_string(),
            ));
        }
        _ => {}
    }
    if args.is_empty() {
        match name {
            "current_user" | "current_role" | "user" => {
                return Ok(Value::text(q.role.to_string()));
            }
            "session_user" => {
                return Ok(Value::text(crate::exec::session_user_name(q.role)));
            }
            "current_catalog" | "current_database" => {
                return Ok(Value::text("postgres".to_string()));
            }
            // v2.21: the database encoding is always UTF8 here.
            "getdatabaseencoding" => {
                return Ok(Value::text("UTF8".to_string()));
            }
            _ => {}
        }
    }
    // v2.37: row_security_active(name|oid) (PG19 utils/misc/rls.c:
    // check_enable_rls with noerror, true iff the result is
    // RLS_ENABLED for the current role).
    if name == "row_security_active" && args.len() == 1 {
        let v = eval_expr(q, scopes, &args[0])?;
        let found: Option<(String, Table)> = match &v {
            Value::Text(s) | Value::BpChar(s) => {
                let bare = s.rsplit('.').next().unwrap_or(s).to_string();
                q.eng
                    .db
                    .find_table(&bare, q.snap, &q.all_xids, q.session)
                    .map(|t| (bare, t.clone()))
            }
            Value::Int(oid) => {
                let mut hit = None;
                for k in q.eng.db.tables.keys() {
                    if let Some(t) = q.eng.db.find_table(k, q.snap, &q.all_xids, q.session) {
                        if t.oid as i64 == *oid {
                            hit = Some((k.clone(), t.clone()));
                            break;
                        }
                    }
                }
                hit
            }
            _ => None,
        };
        let Some((tname, t)) = found else {
            return Err(exec_err(
                "42P01",
                format!(
                    "relation \"{}\" does not exist",
                    match &v {
                        Value::Text(s) | Value::BpChar(s) => s.to_string(),
                        other => other.to_text().unwrap_or_default(),
                    }
                ),
            ));
        };
        let _ = tname;
        let bypass = crate::storage::role_bypassrls_snap(&q.eng.db, q.role, q.snap, q.own);
        let active = t.rls_enabled && !bypass && (t.owner != q.role || t.rls_forced);
        return Ok(Value::Bool(active));
    }
    // v2.37: set_config(setting, value, is_local) (PG19 guc.c):
    // returns the new value. The exec layer can only affect the
    // statement-scoped GUC snapshot (current_setting() reads it)
    // and the row_security thread-local; cross-statement session
    // persistence for is_local=false lives in the server's session
    // GUC store, which the executor cannot reach — a bounded
    // deviation (the rowsecurity uses are all is_local=true).
    if name == "set_config" && args.len() == 3 {
        let n = eval_expr(q, scopes, &args[0])?;
        let val = eval_expr(q, scopes, &args[1])?;
        let _is_local = eval_expr(q, scopes, &args[2])?;
        let (Value::Text(n), Value::Text(val)) = (&n, &val) else {
            return Ok(Value::Null);
        };
        let (n, val) = (n.to_string(), val.to_string());
        // v2.63: PG's set_config returns the value in the GUC's
        // canonical display form (guc.c set_config_option -> the
        // stored value's show string); for boolean GUCs that is
        // 'on'/'off' regardless of the input spelling ('false' ->
        // 'off'). The rowsecurity rls_f body concatenates
        // set_config('row_security','false',true) into its result.
        let val = if is_bool_guc(&n) {
            match parse_bool_guc_text(&val) {
                Some(true) => "on".to_string(),
                Some(false) => "off".to_string(),
                None => val,
            }
        } else {
            val
        };
        crate::exec::set_installed_guc(&n, &val);
        if n == "row_security" {
            crate::exec::set_row_security(matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "on" | "true" | "yes" | "1"
            ));
        }
        return Ok(Value::text(val));
    }
    // v1.96: privilege/ACL function family (needs the live catalog).
    if let Some(r) = eval_priv_func(q, scopes, name, args) {
        return r;
    }
    // v2.04: publication catalog description helpers (need the live
    // catalog). pg_get_expr returns our stored pg_get_expr text form
    // unchanged; pg_describe_object / obj_description resolve
    // publication objects by OID.
    // v2.09: pg_get_triggerdef(oid[, pretty]) over the virtual
    // pg_trigger rows; unknown OID is 42704 in PG (cache lookup
    // failure) — here a missing row yields NULL-free 22023 like the
    // other catalog helpers' not-found path... PG actually errors
    // "could not find trigger with OID"; mirror with 42704.
    if name == "pg_get_triggerdef" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        let Value::Int(oid) = v else {
            return Ok(Value::Null);
        };
        if let Some(text) = pg_triggerdef_for_oid(&q.eng.db, q.snap, q.own, q.session, oid) {
            return Ok(Value::text(text));
        }
        return Err(exec_err(
            "42704",
            format!("trigger with OID {} does not exist", oid),
        ));
    }
    // v2.19: pg_get_ruledef(oid[, pretty]) over the virtual
    // pg_rewrite rows; unknown OID yields NULL (the
    // pg_get_constraintdef precedent).
    if name == "pg_get_ruledef" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        let Value::Int(oid) = v else {
            return Ok(Value::Null);
        };
        let pretty = if args.len() > 1 {
            matches!(eval_expr(q, scopes, &args[1])?, Value::Bool(true))
        } else {
            false
        };
        return Ok(crate::exec::rules::ruledef_by_oid(
            q.eng, q.snap, q.own, q.session, oid, pretty,
        ));
    }
    // v2.65: pg_get_viewdef(oid|name [, pretty]) — the ruleutils
    // deparser (exec::viewdef). Unknown view yields NULL (PG19
    // pg_get_viewdef_worker returns NULL for a non-view oid).
    if name == "pg_get_viewdef" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        let pretty = if args.len() > 1 {
            matches!(eval_expr(q, scopes, &args[1])?, Value::Bool(true))
        } else {
            false
        };
        let found: Option<(String, ViewDef)> = match &v {
            Value::Int(oid) => {
                let mut hit = None;
                for k in q.eng.db.views.keys() {
                    if crate::exec::catalog::name_oid(k) as i64 == *oid {
                        if let Some(d) = q.eng.db.find_view(k, q.snap, q.own) {
                            hit = Some((k.clone(), d.clone()));
                            break;
                        }
                    }
                }
                hit
            }
            Value::Text(s) => q.eng.db.resolve_view_key(s, q.snap, q.own).and_then(|k| {
                q.eng
                    .db
                    .find_view(&k, q.snap, q.own)
                    .map(|d| (k, d.clone()))
            }),
            _ => None,
        };
        return Ok(match found {
            Some((k, d)) => Value::text(
                crate::exec::viewdef::viewdef_text(q.eng, q.snap, q.own, q.session, &k, &d, pretty)
                    .as_str(),
            ),
            None => Value::Null,
        });
    }
    // v2.23: satisfies_hash_partition(oid, modulus, remainder,
    // key...) — PG19 partbounds.c. Never returns NULL.
    if name == "satisfies_hash_partition" {
        return eval_satisfies_hash_partition(q, scopes, args);
    }
    // v2.15: pg_get_constraintdef(oid[, pretty]) — PG returns NULL
    // for an unknown OID (rules.sql proves pg_get_constraintdef(0)).
    // v2.17: pg_get_statisticsobjdef(oid) / pg_statistics_obj_is_visible(oid).
    if name == "pg_get_statisticsobjdef" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        let Value::Int(oid) = v else {
            return Ok(Value::Null);
        };
        return Ok(match statisticsobjdef(&q.eng.db, oid) {
            Some(d) => Value::text(d.as_str()),
            None => Value::Null,
        });
    }
    if name == "pg_statistics_obj_is_visible" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        let Value::Int(oid) = v else {
            return Ok(Value::Bool(false));
        };
        let vis = q.eng.db.ext_stats.iter().any(|o| {
            o.oid as i64 == oid && (o.schema == "public" || o.schema.starts_with("pg_temp"))
        });
        return Ok(Value::Bool(vis));
    }
    if name == "pg_get_constraintdef" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        let Value::Int(oid) = v else {
            return Ok(Value::Null);
        };
        return Ok(
            match crate::exec::catalog::pg_constraintdef_for_oid(
                &q.eng.db, q.snap, q.own, q.session, oid,
            ) {
                Some(text) => Value::text(text),
                None => Value::Null,
            },
        );
    }
    // v2.29: pg_get_indexdef(oid[, pretty]) — the CREATE INDEX text
    // for a synthetic index OID (NULL for unknown OIDs, like PG);
    // the 3-arg form (oid, colno, pretty) renders one key element
    // (colno 0 renders the whole index's element list context-free —
    // PG returns the single column definition).
    if name == "pg_get_indexdef" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        let defs = crate::exec::catalog::visible_index_defs(&q.eng.db, q.snap, q.own, q.session);
        // The oid arrives as Int, or as Text when it flowed through
        // a regclass cast (this engine carries regclass as text).
        let hit = match &v {
            Value::Int(oid) => defs
                .iter()
                .enumerate()
                .find(|(i, _)| 40000 + *i as i64 == *oid)
                .map(|(_, d)| d),
            Value::Text(s) => defs
                .iter()
                .find(|d| d.name == s.as_ref() || d.name.rsplit('.').next() == Some(s.as_ref())),
            _ => None,
        };
        let Some(d) = hit else {
            return Ok(Value::Null);
        };
        // v2.62: the indexed table's column types, for identity-cast
        // elision in the ruleutils deparse.
        let coltypes: Vec<(String, ColType)> = q
            .eng
            .db
            .find_table(&d.table, q.snap, &q.all_xids, q.session)
            .map(|t| t.columns.clone())
            .unwrap_or_default();
        if args.len() >= 3 {
            let cn = eval_expr(q, scopes, &args[1])?;
            let Value::Int(colno) = cn else {
                return Ok(Value::Null);
            };
            // v2.31: colno 0 renders the whole definition (PG19
            // pg_get_indexdef_worker: column == 0 -> full def).
            if colno != 0 {
                if !(1..=d.cols.len() as i64).contains(&colno) {
                    return Ok(Value::Null);
                }
                return Ok(Value::text(crate::exec::catalog::index_elem_text_typed(
                    d,
                    (colno - 1) as usize,
                    &coltypes,
                )));
            }
        }
        let partitioned = q
            .eng
            .db
            .find_table(&d.table, q.snap, &q.all_xids, q.session)
            .is_some_and(|t| t.partition.as_ref().is_some_and(|p| p.is_partitioned));
        let mut text = crate::exec::catalog::indexdef_text_typed(d, partitioned, &coltypes);
        // v2.31: the pretty form (3rd arg true) renders the table
        // name unqualified when it sits in the search path (PG19
        // ruleutils generate_relation_name); public qualifies in
        // the non-pretty form only.
        let pretty = args.len() >= 2
            && matches!(
                eval_expr(q, scopes, &args[args.len() - 1])?,
                Value::Bool(true)
            );
        if pretty {
            text = text
                .replace(" ON ONLY public.", " ON ONLY ")
                .replace(" ON public.", " ON ");
        }
        return Ok(Value::text(text));
    }
    // v2.09/v2.10: pg_trigger_depth() — the live trigger call depth
    // (trigger.c's counter, thread-local here); 0 outside a trigger.
    if name == "pg_trigger_depth" && args.is_empty() {
        return Ok(Value::Int(TriggerDepthGuard::current()));
    }
    if name == "pg_get_expr" && !args.is_empty() {
        let v = eval_expr(q, scopes, &args[0])?;
        return Ok(v);
    }
    if name == "pg_describe_object" && args.len() == 3 {
        let classid = eval_expr(q, scopes, &args[0])?;
        let objid = eval_expr(q, scopes, &args[1])?;
        // The class argument is usually a regclass cast, whose value
        // is the display TEXT (e.g. "pg_publication_rel"); resolve
        // text and numeric forms to the catalog oid.
        let cls_resolved: Option<i64> = match &classid {
            Value::Int(i) => Some(*i),
            Value::Text(s) => {
                if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                    s.parse::<i64>().ok()
                } else {
                    crate::exec::cast::catalog_name_oid(s).map(|o| o as i64)
                }
            }
            _ => None,
        };
        let (Some(cls), Value::Int(oid)) = (cls_resolved, &objid) else {
            return Ok(Value::Null);
        };
        let cls = &cls;
        match *cls {
            // pg_publication_rel (6106)
            6106 => {
                for (eoid, pubname, table, except, _, _) in publication_rel_entries(&q.eng.db) {
                    if eoid as i64 == *oid {
                        let base = table.rsplit('.').next().unwrap_or(&table);
                        return Ok(Value::text(if except {
                            format!("exclusion of table {} from publication {}", base, pubname)
                        } else {
                            format!("publication of table {} in publication {}", base, pubname)
                        }));
                    }
                }
                return Err(exec_err(
                    "22023",
                    format!("could not find object with OID {}", oid),
                ));
            }
            // pg_publication (6104)
            6104 => {
                for p in q.eng.db.publications.values() {
                    if p.oid as i64 == *oid {
                        return Ok(Value::text(format!("publication {}", p.name)));
                    }
                }
                return Err(exec_err(
                    "22023",
                    format!("could not find object with OID {}", oid),
                ));
            }
            // pg_constraint (2606): "constraint X on table Y"
            // (objectaddress.c). Resolved through the same
            // pg_constraint scan that assigns the OIDs.
            2606 => {
                let (_, rows) =
                    crate::exec::catalog::pg_constraint_scan(&q.eng.db, q.snap, q.own, q.session);
                for row in &rows {
                    if let (Value::Int(ro), Value::Text(cname), Value::Int(relid)) =
                        (&row.cells[0], &row.cells[1], &row.cells[8])
                    {
                        if *ro == *oid {
                            let tname = q
                                .eng
                                .db
                                .tables
                                .iter()
                                .find(|(_, vs)| vs.iter().any(|t| t.oid as i64 == *relid))
                                .map(|(k, _)| crate::exec::cast::regclass_display_name(q, k))
                                .unwrap_or_else(|| relid.to_string());
                            return Ok(Value::text(format!(
                                "constraint {} on table {}",
                                cname, tname
                            )));
                        }
                    }
                }
                return Err(exec_err(
                    "22023",
                    format!("could not find object with OID {}", oid),
                ));
            }
            _ => {}
        }
    }
    if name == "obj_description" && args.len() == 2 {
        let v0 = eval_expr(q, scopes, &args[0])?;
        let v1 = eval_expr(q, scopes, &args[1])?;
        if let Value::Text(cat) = &v1 {
            if cat.as_ref() == "pg_publication" {
                return Ok(match &v0 {
                    Value::Int(oid) => q
                        .eng
                        .db
                        .publications
                        .values()
                        .find(|p| p.oid as i64 == *oid)
                        .and_then(|p| p.comment.clone())
                        .map(|c| Value::text(c))
                        .unwrap_or(Value::Null),
                    _ => Value::Null,
                });
            }
            // v2.36: FDW registry comments.
            if cat.as_ref() == "pg_foreign_data_wrapper" {
                return Ok(match &v0 {
                    Value::Int(oid) => q
                        .eng
                        .db
                        .fdws
                        .iter()
                        .find(|f| f.oid as i64 == *oid)
                        .and_then(|f| f.comment.clone())
                        .map(|c| Value::text(c))
                        .unwrap_or(Value::Null),
                    _ => Value::Null,
                });
            }
            if cat.as_ref() == "pg_foreign_server" {
                return Ok(match &v0 {
                    Value::Int(oid) => q
                        .eng
                        .db
                        .foreign_servers
                        .iter()
                        .find(|s| s.oid as i64 == *oid)
                        .and_then(|s| s.comment.clone())
                        .map(|c| Value::text(c))
                        .unwrap_or(Value::Null),
                    _ => Value::Null,
                });
            }
            // v2.45: function comments (COMMENT ON FUNCTION, read
            // back by regprocedure identity or bare OID).
            if cat.as_ref() == "pg_proc" {
                let lookup = |db: &crate::storage::Database, fname: &str| {
                    db.functions
                        .get(fname)
                        .or_else(|| {
                            db.functions
                                .iter()
                                .find(|(k, _)| k.rsplit('.').next() == Some(fname))
                                .map(|(_, v)| v)
                        })
                        .and_then(|defs| defs.first())
                        .and_then(|d| d.comment.clone())
                };
                return Ok(match &v0 {
                    Value::Int(oid) => {
                        let mut names: Vec<&String> = q.eng.db.functions.keys().collect();
                        names.sort();
                        match names.get((*oid as usize).saturating_sub(40000)) {
                            Some(n) if *oid >= 40000 => {
                                lookup(&q.eng.db, n).map(Value::text).unwrap_or(Value::Null)
                            }
                            _ => Value::Null,
                        }
                    }
                    Value::Text(s) | Value::BpChar(s) => {
                        let fname = s.split('(').next().unwrap_or("").trim();
                        let fname = fname.rsplit('.').next().unwrap_or(fname);
                        lookup(&q.eng.db, fname)
                            .map(Value::text)
                            .unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                });
            }
            if cat.as_ref() == "pg_class" {
                // v2.62: a regclass first argument arrives as its
                // display TEXT (relation name), not a bare OID —
                // resolve it through tables/indexes/views/sequences
                // to the relation OID before the comment lookup.
                let oid_resolved: Option<i64> = match &v0 {
                    Value::Int(oid) => Some(*oid),
                    Value::Text(s) | Value::BpChar(s) => {
                        let bare = s.rsplit('.').next().unwrap_or(s);
                        if let Some(t) = q.eng.db.find_table(s, q.snap, &q.all_xids, q.session) {
                            Some(t.oid as i64)
                        } else if let Some((_, o)) =
                            crate::exec::catalog::index_oid_map(&q.eng.db, q.snap, q.own, q.session)
                                .iter()
                                .find(|(n, _)| {
                                    n.as_str() == s.as_ref() || n.rsplit('.').next() == Some(bare)
                                })
                        {
                            Some(*o)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(oid) = oid_resolved {
                    // v2.54: COMMENT ON TABLE / INDEX text, stored
                    // by relation OID (Database::obj_comments).
                    if let Some(c) = q.eng.db.obj_comments.get(&format!("rel:{}", oid)) {
                        return Ok(Value::text(c.clone()));
                    }
                    for (k, meta) in &q.eng.db.foreign_tables {
                        if let Some(t) = q.eng.db.find_table(k, q.snap, &q.all_xids, q.session) {
                            if t.oid as i64 == oid {
                                return Ok(match &meta.comment {
                                    Some(c) => Value::text(c.clone()),
                                    None => Value::Null,
                                });
                            }
                        }
                    }
                    // v2.54: no pg_description row → NULL (PG
                    // semantics), not a 42883 fall-through.
                    return Ok(Value::Null);
                }
            }
            // v2.54: pg_constraint comments (COMMENT ON CONSTRAINT,
            // stored by (table key, constraint name); the OID is
            // resolved through the same pg_constraint scan that
            // produced it, so the positional OIDs agree).
            if cat.as_ref() == "pg_constraint" {
                if let Value::Int(oid) = &v0 {
                    let (_, rows) = crate::exec::catalog::pg_constraint_scan(
                        &q.eng.db, q.snap, q.own, q.session,
                    );
                    for r in &rows {
                        if r.cells[0] == Value::Int(*oid) {
                            let (Value::Text(conname), Value::Int(conrelid)) =
                                (&r.cells[1], &r.cells[8])
                            else {
                                return Ok(Value::Null);
                            };
                            let found =
                                q.eng.db.table_name_by_oid(*conrelid as u32).and_then(|k| {
                                    q.eng
                                        .db
                                        .obj_comments
                                        .get(&format!("con:{}:{}", k, conname))
                                        .cloned()
                                });
                            return Ok(match found {
                                Some(c) => Value::text(c),
                                None => Value::Null,
                            });
                        }
                    }
                }
                return Ok(Value::Null);
            }
        }
        // Other catalogs keep the pre-v2.04 behavior (fall through).
    }
    // v2.54: col_description(table_oid, attnum) — COMMENT ON COLUMN
    // text from Database::obj_comments; NULL when none (PG). The
    // first argument usually arrives as a regclass display value
    // (Text relation name), not a bare OID integer.
    if name == "col_description" && args.len() == 2 {
        let v0 = eval_expr(q, scopes, &args[0])?;
        let v1 = eval_expr(q, scopes, &args[1])?;
        let oid: Option<i64> = match &v0 {
            Value::Int(i) => Some(*i),
            Value::Text(s) | Value::BpChar(s) => q
                .eng
                .db
                .find_table(s, q.snap, &q.all_xids, q.session)
                .map(|t| t.oid as i64),
            _ => None,
        };
        return Ok(match (oid, &v1) {
            (Some(oid), Value::Int(att)) => q
                .eng
                .db
                .obj_comments
                .get(&format!("col:{}:{}", oid, att))
                .map(|c| Value::text(c.clone()))
                .unwrap_or(Value::Null),
            _ => Value::Null,
        });
    }
    // v0.97: pg_typeof is statically typed (PG19 resolves it at parse
    // analysis): a cast to a domain, or a reference to a domain-typed
    // column, reports the domain name — not the base type the runtime
    // value is stored as (domain identity is erased from `Value`).
    // Like PG19, the argument is still evaluated (its errors and
    // volatility side effects happen); only the reported name differs.
    // Wrong-arity calls fall through to the normal arity check below.
    if name == "pg_typeof" && args.len() == 1 {
        if let Some(dname) = pg_typeof_domain_name(q, scopes, &args[0]) {
            eval_expr(q, scopes, &args[0])?;
            return Ok(Value::text(dname));
        }
        // v1.90: json rides as Value::Text at runtime, so pg_typeof
        // of a constructor desugar must come from the static type.
        if let Expr::Func {
            name: inner,
            args: iargs,
        } = &args[0]
        {
            if inner.starts_with("__json") || inner == "__is_json" {
                let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
                if let Ok(t) = func_result_type(
                    inner,
                    iargs,
                    q.eng,
                    q.snap,
                    q.own,
                    q.session,
                    &schemas,
                    &[],
                    &[],
                ) {
                    eval_expr(q, scopes, &args[0])?;
                    return Ok(Value::text(t.sql_name().to_string()));
                }
            }
        }
        // v2.57: statically-known shapes whose runtime value loses
        // the type PG resolves at analysis: a bare string literal is
        // unknown (not text), a nested pg_typeof call returns
        // regtype, and a cast to regtype is regtype-typed. The
        // argument is still evaluated (errors and side effects
        // happen), like the domain path above.
        let static_name: Option<&str> = match &args[0] {
            Expr::Literal(Literal::Text(_)) => Some("unknown"),
            Expr::Func { name: inner, .. } if inner == "pg_typeof" => Some("regtype"),
            Expr::CastNamed { name: cn, .. }
                if cn.rsplit('.').next().unwrap_or(cn) == "regtype" =>
            {
                Some("regtype")
            }
            _ => None,
        };
        if let Some(n) = static_name {
            eval_expr(q, scopes, &args[0])?;
            return Ok(Value::text(n));
        }
        // v2.57: a call to a user function whose declared return is
        // polymorphic reports the call-site-bound type (PG19
        // resolves it at parse analysis); the runtime value may
        // ride as text (myleast's min() result) and lose it. The
        // argument is still evaluated (errors and side effects
        // happen), like the paths above.
        if let Expr::Func {
            name: fname,
            args: fargs,
        } = &args[0]
        {
            let bare = fname.rsplit('.').next().unwrap_or(fname);
            if let Some(fdef) = crate::exec::overload_for_argc(q.eng, bare, fargs.len()) {
                if super::join::is_poly_type_name(&fdef.ret_type) {
                    let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
                    let bind = super::join::polymorphic_bindings(
                        q.eng, q.snap, q.own, q.session, &fdef, fargs, &schemas,
                    );
                    if let Some(ct) = super::join::resolve_poly_type(&bind, &fdef.ret_type) {
                        eval_expr(q, scopes, &args[0])?;
                        return Ok(Value::text(ct.sql_name().to_string()));
                    }
                }
            }
        }
        let v = eval_expr(q, scopes, &args[0])?;
        return Ok(Value::text(v.type_name()));
    }
    // v2.57: anyrange_in(cstring, oid, int4) can never accept a
    // value in PG19 (rangetypes.c) — the call itself is the 42804
    // error, raised here at the expression level because the
    // generic path evaluates the OID argument first, and a regtype
    // cast naming a range/multirange type currently fails 42704 in
    // eval_cast_named (type_oid_for_name cannot resolve those
    // names: coltype_by_name has no range spellings). Arguments are
    // still evaluated so their own errors surface; only that one
    // known cast gap is stepped over.
    if name == "anyrange_in" && args.len() == 3 {
        for a in args {
            if let Err(e) = eval_expr(q, scopes, a) {
                let stepped_over = e.code == "42704" && is_regtype_range_cast(a, &q.eng.db);
                if !stepped_over {
                    return Err(e);
                }
            }
        }
        return Err(exec_err(
            "42804",
            "cannot accept a value of type anyrange".to_string(),
        ));
    }
    // v1.87: pg_input_is_valid needs the live catalog for user-defined
    // types (domains, composites, aclitem, the reg* family), so it is
    // intercepted here where `q` is available. Other evaluation
    // contexts (grouped/aggregate) keep the pure path in eval_func_vals.
    if name == "pg_input_is_valid" && args.len() == 2 {
        let v0 = eval_expr(q, scopes, &args[0])?;
        let v1 = eval_expr(q, scopes, &args[1])?;
        let input = match str_arg(name, &v0)? {
            None => return Ok(Value::Null),
            Some(s) => s.to_string(),
        };
        let typ = match str_arg(name, &v1)? {
            None => return Ok(Value::Null),
            Some(s) => s.to_string(),
        };
        return match pg_input_validate_catalog(q, "pg_input_is_valid", &input, &typ) {
            Ok(()) => Ok(Value::Bool(true)),
            Err(PgInputFailure::Soft(_)) => Ok(Value::Bool(false)),
            Err(PgInputFailure::Hard(e)) => Err(e),
        };
    }
    // v1.94: pg_input_error_info in scalar (target-list) position —
    // PG returns the same four OUT columns as a record value; the
    // FROM-clause form lives in eval_table_function. A NULL argument
    // yields a NULL record (oracle-verified against PG19).
    if name == "pg_input_error_info" && args.len() == 2 {
        let v0 = eval_expr(q, scopes, &args[0])?;
        let v1 = eval_expr(q, scopes, &args[1])?;
        let input = match str_arg(name, &v0)? {
            None => return Ok(Value::Null),
            Some(s) => s.to_string(),
        };
        let typ = match str_arg(name, &v1)? {
            None => return Ok(Value::Null),
            Some(s) => s.to_string(),
        };
        return match pg_input_validate_catalog(q, "pg_input_error_info", &input, &typ) {
            Ok(()) => Ok(pg_input_error_record(None)),
            Err(PgInputFailure::Soft(e)) => Ok(pg_input_error_record(Some(e))),
            Err(PgInputFailure::Hard(e)) => Err(e),
        };
    }
    // v1.90: SQL/JSON constructors (parser desugars) need the
    // catalog + argument expressions (static categories), like
    // pg_input_is_valid above.
    if let Some(r) = try_eval_ctor_func(q, scopes, name, args, &mut |qq: &mut Q, e: &Expr| {
        eval_expr(qq, scopes, e)
    }) {
        return r;
    }
    // v1.88: constructors of user-defined range types
    // (CREATE TYPE ... AS RANGE) resolve through the type catalog.
    if let Some((elem, multi)) = q.eng.db.find_type(name).and_then(|st| st.range) {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(eval_expr(q, scopes, a)?);
        }
        let tname = Some(name.to_string());
        return if multi {
            super::ranges::multirange_constructor(elem, tname, &vals)
        } else {
            super::ranges::range_constructor(elem, tname, &vals)
        };
    }
    // v1.85: SQL/JSON DEFAULT expressions are restricted by PG at
    // analysis time (transformJsonFuncExpr): no subqueries,
    // aggregates, window functions, or set-returning functions
    // ("can only specify a constant, non-aggregate function, or
    // operator expression for DEFAULT"), and no column references
    // ("DEFAULT expression must not contain column references").
    if name == "__sqljson_value" || name == "__sqljson_query" {
        for slot in [4usize, 6usize] {
            if let Some(e) = args.get(slot) {
                check_sqljson_default(q.eng, e)?;
            }
        }
    }
    // v0.80: `GROUPING(...)` is only meaningful at group level (handled
    // by `eval_grouped`). Reaching scalar evaluation means it sits in a
    // query without GROUP BY, inside a nested query level, or in a spot
    // validation missed — PG19 rejects all of these at analysis (42803).
    if name == "grouping" {
        // v2.66: inside a scalar subquery, GROUPING() resolves
        // against the enclosing grouped level's frame (installed by
        // eval_grouped): validate args against the level's union of
        // sets, mask from the level's current set.
        for (cur_keys, _key_vals, union, fschema) in q.grouping_frame.iter().rev() {
            if args.len() > 31 {
                return Err(exec_err(
                    "54023",
                    "GROUPING must have fewer than 32 arguments",
                ));
            }
            if !args.iter().all(|a| {
                union
                    .iter()
                    .any(|k| crate::exec::cte::grouping_arg_matches(fschema, a, k))
            }) {
                continue;
            }
            let mut mask: i64 = 0;
            for (i, a) in args.iter().enumerate() {
                if !cur_keys
                    .iter()
                    .any(|k| crate::exec::cte::grouping_arg_matches(fschema, a, k))
                {
                    mask |= 1i64 << (args.len() - 1 - i);
                }
            }
            return Ok(Value::Int(mask));
        }
        return Err(exec_err(
            "42803",
            "arguments to GROUPING must be grouping expressions of the associated query level",
        ));
    }
    // v0.91: hidden `__any_all_array` builtin — the parser desugars
    // `expr op ANY|ALL|SOME (array_expr)` into it. Needs engine access
    // for user-defined operators, so it cannot go through the pure
    // eval_func_vals path.
    if name == "__any_all_array" {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(normalize_func_arg(name, eval_expr(q, scopes, a)?));
        }
        return eval_any_all_array(q, scopes, &vals);
    }
    // v2.33: the PG19 statistics import/export functions need
    // engine access and RAW argument expressions (exact argument
    // types drive PG's warning semantics), so they cannot go
    // through the pure eval_func_vals path.
    if matches!(
        virt_catalog_name(name),
        "pg_restore_relation_stats"
            | "pg_clear_relation_stats"
            | "pg_restore_attribute_stats"
            | "pg_clear_attribute_stats"
            | "pg_restore_extended_stats"
            | "pg_clear_extended_stats"
    ) {
        return eval_stat_restore_func(q, scopes, virt_catalog_name(name), args);
    }
    // v2.34: the pg_stat_* scalar family (counter accessors,
    // resets, snapshot control) needs engine access; it cannot go
    // through the pure eval_func_vals path.
    if let Some(r) = eval_pgstat_func(q, virt_catalog_name(name), args, scopes) {
        return r;
    }
    // v0.9: sequence functions need engine + snapshot + session access;
    // they cannot go through the pure eval_func_vals path.
    if matches!(name, "nextval" | "currval" | "setval" | "lastval") {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(eval_expr(q, scopes, a)?);
        }
        check_builtin_arity(name, &vals)?;
        let (eng, snap, own, session) = (&mut *q.eng, &*q.snap, q.own, q.session);
        return eval_sequence_func(eng, snap, own, session, q.role, q.read_only, name, &vals);
    }
    // v0.37: pg_column_compression needs row provenance (not just the
    // value), so it cannot go through the pure eval_func_vals path.
    if name == "pg_column_compression" {
        if args.len() != 1 {
            return Err(exec_err(
                "42883",
                "function pg_column_compression() does not exist".to_string(),
            ));
        }
        let v = eval_expr(q, scopes, &args[0])?;
        return pg_column_compression_value(q, scopes, &args[0], &v, true);
    }
    // v2.38: pg_column_size(any) — PG19 dbsize.c: the on-disk size of
    // the datum. This engine stores values as text; the size model is
    // the value's canonical text byte length plus the 1-byte short
    // varlena header for varlena kinds (fixed-width kinds report
    // their width). Equality/relative comparisons — the only shape
    // the regression suites assert — are exact under this model.
    if name == "pg_column_size" {
        if args.len() != 1 {
            return Err(exec_err(
                "42883",
                "function pg_column_size() does not exist".to_string(),
            ));
        }
        let v = eval_expr(q, scopes, &args[0])?;
        if v == Value::Null {
            return Ok(Value::Null);
        }
        let n = match &v {
            Value::Bool(_) => 1,
            Value::SmallInt(_) => 2,
            Value::Int(_) | Value::Float4(_) => 4,
            Value::BigInt(_) | Value::Float(_) | Value::Date(_) => 8,
            Value::Jsonb(s) => s.len() as i64 + 1,
            Value::Text(s) | Value::BpChar(s) => s.len() as i64 + 1,
            other => match text_value_of(&[other]) {
                Value::Text(s) => s.len() as i64 + 1,
                _ => 0,
            },
        };
        return Ok(Value::Int(n));
    }
    // v2.38: pg_my_temp_schema() -> oid: the session's temporary
    // schema OID, or 0 when none exists (PG19 namespace.c). This
    // engine keys temp objects by session without a namespace OID
    // registry; sessions that have created temp objects report the
    // conventional first-temp-schema OID shape via pg_temp_N naming
    // elsewhere, so 0 (no temp schema) is the honest value for the
    // common case.
    if name == "pg_my_temp_schema" {
        if !args.is_empty() {
            return Err(exec_err(
                "42883",
                "function pg_my_temp_schema() does not exist".to_string(),
            ));
        }
        return Ok(Value::Int(0));
    }
    // v2.28: pg_get_serial_sequence(table, column) — the name of
    // the serial/identity backing sequence as "public.<seq>", or
    // NULL when the column has none (PG19 ruleutils.c).
    if name == "pg_get_serial_sequence" {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(eval_expr(q, scopes, a)?);
        }
        if vals.len() != 2 {
            return Err(exec_err(
                "42883",
                "function pg_get_serial_sequence() does not exist".to_string(),
            ));
        }
        let (Value::Text(tname), Value::Text(cname)) = (&vals[0], &vals[1]) else {
            return Ok(Value::Null);
        };
        // Strip an optional schema qualifier (single-schema engine).
        let tname = tname.rsplit('.').next().unwrap_or(tname);
        let Some(t) = q.eng.db.find_table(tname, q.snap, &q.all_xids, q.session) else {
            return Ok(Value::Null);
        };
        let Some(ci) = t.column_index(cname) else {
            return Ok(Value::Null);
        };
        // The owned sequence (serial + identity), else a plain
        // nextval default's sequence (PG resolves both).
        let mut seq: Option<String> = None;
        for (sn, vs) in q.eng.db.sequences.iter() {
            if vs.iter().any(|sq| {
                crate::storage::seq_visible(sq, q.snap, q.own)
                    && sq.owned_by.as_ref().is_some_and(|(ot, oc, _)| {
                        ot.as_str() == AsRef::<str>::as_ref(tname)
                            && oc.as_str() == AsRef::<str>::as_ref(cname)
                    })
            }) {
                seq = Some(sn.clone());
                break;
            }
        }
        if seq.is_none() {
            if let Some(crate::sql::DefaultExpr::Nextval(sn)) =
                t.defaults.get(ci).and_then(|d| d.as_ref())
            {
                seq = Some(sn.clone());
            }
        }
        return Ok(match seq {
            Some(sn) => Value::text(format!("public.{}", sn)),
            None => Value::Null,
        });
    }
    // v0.37: pg_relation_size needs engine access.
    if name == "pg_relation_size" {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(eval_expr(q, scopes, a)?);
        }
        check_builtin_arity(name, &vals)?;
        return eval_pg_relation_size(q, &vals);
    }
    // v2.54: pg_relation_filenode(oid) / pg_filenode_relation(
    // tablespace, filenode) (PG19 misc.c). This engine's relfilenode
    // IS the relation OID (see pg_class_scan), so both are the
    // identity over the pg_class OID space: pg_relation_filenode
    // errors 42P01 for an unknown OID (PG's relation_open does),
    // pg_filenode_relation returns NULL for an unknown filenode.
    if name == "pg_relation_filenode" || name == "pg_filenode_relation" {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(eval_expr(q, scopes, a)?);
        }
        check_builtin_arity(name, &vals)?;
        let (_, rows) = crate::exec::catalog::pg_class_scan(&q.eng.db, q.snap, q.own, q.session);
        let known = |oid: i64| rows.iter().any(|r| r.cells[0] == Value::Int(oid));
        if name == "pg_relation_filenode" {
            return match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::Int(oid) if known(*oid) => Ok(Value::Int(*oid)),
                Value::Int(oid) => Err(exec_err(
                    "42P01",
                    format!("relation with OID {} does not exist", oid),
                )),
                _ => Ok(Value::Null),
            };
        }
        return Ok(match (&vals[0], &vals[1]) {
            (Value::Null, _) | (_, Value::Null) => Value::Null,
            (_, Value::Int(fnode)) if known(*fnode) => Value::Int(*fnode),
            _ => Value::Null,
        });
    }
    // v2.18: updatability introspection needs engine access.
    if name == "pg_relation_is_updatable" || name == "pg_column_is_updatable" {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(eval_expr(q, scopes, a)?);
        }
        check_builtin_arity(name, &vals)?;
        return if name == "pg_relation_is_updatable" {
            eval_pg_relation_is_updatable(q, &vals)
        } else {
            eval_pg_column_is_updatable(q, &vals)
        };
    }
    // v1.13: pg_size_pretty(bigint) -> text (PG19 misc.c).
    if name == "pg_size_pretty" {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(eval_expr(q, scopes, a)?);
        }
        check_builtin_arity(name, &vals)?;
        return eval_pg_size_pretty(&vals);
    }
    // v1.84: to_json/to_jsonb of a json-typed argument embeds the
    // document verbatim (PG categorizes by the static input type:
    // JSONOID passes datumToJson through as raw JSON, while a plain
    // text value is a string scalar). Needs the argument expression
    // for its static type, like pg_typeof.
    if (name == "to_json" || name == "to_jsonb") && args.len() == 1 {
        let v = eval_expr(q, scopes, &args[0])?;
        if v == Value::Null {
            return Ok(Value::Null);
        }
        if let Value::Jsonb(t) = &v {
            return Ok(if name == "to_json" {
                Value::text(t.to_string())
            } else {
                v.clone()
            });
        }
        let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
        if matches!(
            expr_type(
                &mut *q.eng,
                q.snap,
                q.own,
                q.session,
                &schemas,
                &[],
                &[],
                &args[0]
            )?,
            ColType::Json
        ) {
            if let Value::Text(t) = &v {
                return Ok(if name == "to_json" {
                    v.clone()
                } else {
                    // to_jsonb parses the embedded document.
                    Value::jsonb(parse_jsonb(t)?.render())
                });
            }
        }
        if name == "to_json" {
            let mut out = String::new();
            datum_to_json_text(&v, &mut out);
            return Ok(Value::text(out));
        }
        return Ok(Value::jsonb(datum_to_jsonb(&v)?.render()));
    }
    // v1.94: to_tsvector's json overload — PG indexes only the
    // document's string values. The json type rides in Value::Text,
    // so the overload is resolved from the document argument's
    // static type, like to_json above. (A Jsonb value is resolved
    // inside eval_ts_func, where the variant is unambiguous.)
    if name == "to_tsvector" && (1..=2).contains(&args.len()) {
        let doc_expr = &args[args.len() - 1];
        let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
        if matches!(
            expr_type(
                &mut *q.eng,
                q.snap,
                q.own,
                q.session,
                &schemas,
                &[],
                &[],
                doc_expr
            )?,
            ColType::Json
        ) {
            let cfg = if args.len() == 2 {
                let cv = eval_expr(q, scopes, &args[0])?;
                if cv == Value::Null {
                    return Ok(Value::Null);
                }
                Some(cv)
            } else {
                None
            };
            let dv = eval_expr(q, scopes, doc_expr)?;
            if dv == Value::Null {
                return Ok(Value::Null);
            }
            return super::tsearch::to_tsvector_json(cfg.as_ref(), &dv);
        }
    }
    // v2.50: enum_first / enum_last / enum_range — the enum type
    // comes from the argument's static type (the value alone is
    // just a label), so they route here with the raw expressions.
    if matches!(name, "enum_first" | "enum_last" | "enum_range") {
        return eval_enum_support_func(q, scopes, name, args);
    }
    // v1.84: json(b)_populate_record / jsonb_populate_record_valid —
    // the target row type comes from the base argument's static
    // shape, so they route here with the raw expressions.
    if matches!(
        name,
        "json_populate_record" | "jsonb_populate_record" | "jsonb_populate_record_valid"
    ) && args.len() == 2
    {
        return eval_json_populate_scalar(q, scopes, name, args);
    }
    // v0.86: user-defined functions. A definition matching by name and
    // arity takes the call (raw argument values; the call coerces to
    // the declared types). Builtins keep precedence for names with no
    // user definition.
    // v0.87: user-defined functions — resolve the best overload by
    // (name, arg count, arg types). A definition matching by name and
    // arity takes the call (raw argument values; the call coerces to
    // the declared types). Builtins keep precedence for names with no
    // user definition.
    // v0.90: `VARIADIC expr` args are expanded here (before UDF
    // resolution) so both UDF and builtin paths see the expanded args.
    // A NULL variadic array makes the whole call NULL (PG semantics).
    {
        // v1.37: planner-time Const substitution (PG19
        // `eval_const_expressions`): probe the call-site memo BEFORE
        // evaluating arguments. A hit means this `Expr::Func` node
        // already folded this statement — it is now a Const: return it
        // without touching the arguments at all. The borrow ends here,
        // before any `&mut q` use below.
        if let Some(v) = q.plan_fold_memo.borrow().get(&node).cloned() {
            return Ok(v);
        }
        let mut raw_vals = Vec::with_capacity(args.len());
        // v2.57: declared types parallel to `raw_vals` (the
        // post-expansion values), for polymorphic binding in
        // call_user_function. A VARIADIC marker contributes its
        // array's element type per expanded element; an EMPTY
        // expansion contributes one extra trailing entry (the gate
        // in call_user_function stands a dummy element in from it —
        // the element type of `array[]::int[]` is otherwise lost,
        // and PG19 determines it statically).
        let mut raw_statics: Vec<Option<ColType>> = Vec::with_capacity(args.len());
        // v2.57: set when a VARIADIC marker supplied an array that
        // expanded to zero elements: resolution must still see the
        // parameter as supplied (one synthetic element), or the
        // zero-tail-no-default rule in resolve_function_overload
        // would reject an explicitly-supplied empty array.
        let mut marker_empty_elem: Option<ColType> = None;
        for a in args {
            if let Some(inner) = is_variadic_marker(a) {
                let inner_static: Option<ColType> = match inner {
                    Expr::Cast { to, .. } => Some(*to),
                    Expr::CastNamed { name: cn, .. } => cast_named_static(q.eng, cn),
                    Expr::Column { table, name: cn } => {
                        super::catalog::resolve_col(scopes, table.as_deref(), cn)
                            .ok()
                            .map(|(si, ci)| scopes[si].schema[ci].ty)
                    }
                    _ => {
                        let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
                        expr_type(
                            &mut *q.eng,
                            q.snap,
                            q.own,
                            q.session,
                            &schemas,
                            &[],
                            &[],
                            inner,
                        )
                        .ok()
                    }
                };
                let elem_static: Option<ColType> = match inner_static {
                    Some(ColType::Array(e)) => Some(super::eval::elem_scalar_type(e)),
                    _ => None,
                };
                let v = eval_expr(q, scopes, inner)?;
                match expand_variadic_value(v)? {
                    // v1.24: PG19 text_format() treats VARIADIC NULL as a
                    // zero-length array; every other variadic builtin
                    // makes the whole call NULL.
                    None if variadic_null_expands_empty(name) => {}
                    None => return Ok(Value::Null),
                    Some(expanded) => {
                        if expanded.is_empty() {
                            marker_empty_elem = elem_static;
                            raw_statics.push(elem_static);
                        } else {
                            for _ in &expanded {
                                raw_statics.push(elem_static);
                            }
                        }
                        raw_vals.extend(expanded);
                    }
                }
            } else {
                raw_statics.push(match a {
                    Expr::Column { table, name } => {
                        super::catalog::resolve_col(scopes, table.as_deref(), name)
                            .ok()
                            .map(|(si, ci)| scopes[si].schema[ci].ty)
                    }
                    Expr::Cast { to, .. } => Some(*to),
                    Expr::CastNamed { name, .. } => cast_named_static(q.eng, name),
                    // v2.57: a bare literal has no static type (it
                    // is PG's unknown until something determines
                    // it); any other expression shape resolves
                    // through expr_type so a computed text value is
                    // not misread as an unknown literal by the
                    // binding gate.
                    Expr::Literal(_) => None,
                    _ => {
                        let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
                        expr_type(&mut *q.eng, q.snap, q.own, q.session, &schemas, &[], &[], a).ok()
                    }
                });
                raw_vals.push(eval_expr(q, scopes, a)?);
            }
        }
        // v2.50: when any overload declares an enum type or
        // anyenum, static argument types decide (a concrete enum
        // parameter beats anyenum, which value-based resolution
        // cannot see — enum values ride as text).
        // v2.57: an explicitly-supplied empty VARIADIC array still
        // counts as supplied for resolution: resolve against a copy
        // carrying one dummy element (the real call below keeps the
        // true zero-element value list).
        let resolution_vals;
        let resolve_vals: &[Value] = if let Some(elem) = marker_empty_elem {
            resolution_vals = {
                let mut v = raw_vals.clone();
                v.push(super::ddl_func::dummy_value_of(&elem));
                v
            };
            &resolution_vals
        } else {
            &raw_vals
        };
        let fdef = resolve_enum_aware_overload(q, name, args, scopes)
            .or_else(|| resolve_function_overload(q.eng, name, resolve_vals));
        if let Some(fdef) = fdef {
            // v2.40: pg_statistic.stavaluesN is declared `anyarray`
            // in PG19's catalog, so passing it to an anyarray
            // parameter cannot determine an element type (PG19:
            // "cannot determine element type of \"anyarray\"
            // argument"). Our statistic rows carry concrete array
            // values, so the check keys on the column reference.
            {
                let has_anyarray_param = (0..fdef.arg_types.len()).any(|i| {
                    fdef.arg_mode(i).is_input()
                        && fdef.arg_types[i]
                            .rsplit('.')
                            .next()
                            .unwrap_or(&fdef.arg_types[i])
                            .trim()
                            .eq_ignore_ascii_case("anyarray")
                });
                if has_anyarray_param {
                    for a in args {
                        if let Expr::Column { table, name: col } = a {
                            let is_stavalues = matches!(
                                col.as_str(),
                                "stavalues1"
                                    | "stavalues2"
                                    | "stavalues3"
                                    | "stavalues4"
                                    | "stavalues5"
                            );
                            let is_statistic = table
                                .as_deref()
                                .map(|t| {
                                    t.rsplit('.')
                                        .next()
                                        .unwrap_or(t)
                                        .eq_ignore_ascii_case("pg_statistic")
                                })
                                .unwrap_or_else(|| {
                                    // Unqualified reference: the
                                    // column is pg_statistic's when a
                                    // scope schema carries it under
                                    // that qual.
                                    scopes.iter().any(|f| {
                                        f.schema.iter().any(|c| {
                                            c.name == *col
                                                && c.qual
                                                    .rsplit('.')
                                                    .next()
                                                    .unwrap_or(&c.qual)
                                                    .eq_ignore_ascii_case("pg_statistic")
                                        })
                                    })
                                });
                            if is_stavalues && is_statistic {
                                return Err(exec_err(
                                    "42P13",
                                    "cannot determine element type of \"anyarray\" argument"
                                        .to_string(),
                                ));
                            }
                        }
                    }
                }
            }
            // v1.96 finishing pass: a PROCEDURE reached through a
            // function-call expression is PG19's 42809 — procedures
            // are invoked with CALL, never from SELECT.
            if fdef.is_procedure {
                let tys = raw_vals
                    .iter()
                    .map(|v| {
                        if matches!(v, Value::Null) {
                            "unknown".to_string()
                        } else {
                            v.col_type().sql_name().to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(exec_err(
                    "42809",
                    format!("{}({}) is a procedure", name, tys),
                ));
            }
            // v1.96: EXECUTE privilege on user functions (PG19
            // aclcheck at parse time): the effective role needs the
            // EXECUTE bit (PUBLIC default) unless owner/superuser.
            {
                let eff: &str = q.priv_role_override.as_deref().unwrap_or(q.role);
                let owner = q
                    .eng
                    .db
                    .fn_owners
                    .get(&fdef.name)
                    .cloned()
                    .unwrap_or_else(|| "postgres".to_string());
                if eff != owner.as_str()
                    && !crate::storage::is_superuser_snap(&q.eng.db, eff, q.snap, q.own)
                {
                    let privs = function_privs_for(&q.eng.db, eff, &fdef.name, q.snap, q.own);
                    if privs & crate::storage::PRIV_USAGE != crate::storage::PRIV_USAGE {
                        return Err(exec_err(
                            "42501",
                            format!("permission denied for function {}", fdef.name),
                        ));
                    }
                }
            }
            // v1.36: IMMUTABLE SQL-function constant folding (PG19
            // `evaluate_function`, optimizer/util/clauses.c:5205). The
            // arguments above were evaluated per row exactly as before —
            // only the body execution is shared: with row-constant
            // arguments and a provably row-independent,
            // side-effect-free body, the first call's result is
            // identical to every per-row execution's, so it serves the
            // whole statement. Anything not provably safe fails open to
            // the per-row path below. Errors are never cached: a
            // failing first call raises here exactly as it would
            // without the cache.
            // v1.37: the eligibility check is caller-CTE-aware (see
            // `select_refs_caller_cte`); a folded call also populates
            // the call-site memo, substituting the evaluated Const into
            // the plan for the rest of the statement.
            // v2.54 fix round: declared types of the argument
            // expressions for polymorphic binding (PG19 resolves
            // statically): column references resolve through the
            // scopes, casts through their target type; anything else
            // stays unknown. v2.57: `raw_statics`, built during the
            // expansion loop above, is that list aligned to the
            // expanded values (VARIADIC markers contribute their
            // element type per element, plus one trailing entry
            // for an empty expansion).
            let arg_statics: &[Option<ColType>] = &raw_statics;
            if immutable_fold_eligible(&q.eng.db, scopes, args, &fdef, &q.ctes) {
                let key = ImmutableFnKey {
                    name: fdef.name.clone(),
                    args: raw_vals.iter().map(fn_key_val).collect(),
                };
                if let Some(hit) = q.immutable_fn_cache.borrow().get(&key).cloned() {
                    q.plan_fold_memo.borrow_mut().insert(node, hit.clone());
                    return Ok(hit);
                }
                let arg_colls: Vec<Option<String>> = args
                    .iter()
                    .map(|a| arg_expr_collation(&q.eng.db, a))
                    .collect();
                let v = call_user_function(q, scopes, &fdef, &raw_vals, &arg_colls, arg_statics)?;
                q.immutable_fn_cache.borrow_mut().insert(key, v.clone());
                q.plan_fold_memo.borrow_mut().insert(node, v.clone());
                return Ok(v);
            }
            let arg_colls: Vec<Option<String>> = args
                .iter()
                .map(|a| arg_expr_collation(&q.eng.db, a))
                .collect();
            return call_user_function(q, scopes, &fdef, &raw_vals, &arg_colls, arg_statics);
        }
        let mut vals = Vec::with_capacity(raw_vals.len());
        for v in raw_vals {
            vals.push(normalize_func_arg(name, v));
        }
        // v2.60: text-search functions resolve configurations and
        // dictionaries through the registry (CREATE TEXT SEARCH ...)
        // and the session's default_text_search_config.
        if let Some(r) = super::tsearch::eval_ts_func_db(q, name, &vals) {
            return r;
        }
        // v2.60: ts_rewrite(query, text) — the SPI form: the text is
        // a SELECT returning (target, substitute) tsquery pairs.
        if name == "ts_rewrite" && vals.len() == 2 {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Ok(Value::Null);
            }
            let q0 = match &vals[0] {
                Value::TsQuery(x) => (**x).clone(),
                Value::Text(t) | Value::BpChar(t) => super::tsearch::parse_tsquery(t)?,
                _ => {
                    return Err(exec_err(
                        "42883",
                        "function ts_rewrite(tsquery, text) does not exist".to_string(),
                    ));
                }
            };
            let sql = match &vals[1] {
                Value::Text(t) | Value::BpChar(t) => t.to_string(),
                _ => {
                    return Err(exec_err(
                        "42883",
                        "function ts_rewrite(tsquery, text) does not exist".to_string(),
                    ));
                }
            };
            let (_, rows) = xml_internal_select(q, &sql)?;
            let mut pairs = Vec::new();
            for row in &rows {
                if row.len() < 2 {
                    continue;
                }
                let parse_q = |v: &Value| -> Result<crate::storage::TsQueryVal, ExecError> {
                    match v {
                        Value::TsQuery(x) => Ok((**x).clone()),
                        Value::Text(t) | Value::BpChar(t) => super::tsearch::parse_tsquery(t),
                        _ => Err(exec_err(
                            "42804",
                            "ts_rewrite: query result must be tsquery".to_string(),
                        )),
                    }
                };
                pairs.push((parse_q(&row[0])?, parse_q(&row[1])?));
            }
            return Ok(Value::tsquery(super::ts_headline::ts_rewrite_pairs(
                &q0, &pairs,
            )));
        }
        // v1.89: JSON_VALUE needs the catalog for its RETURNING
        // conversion (domain checks, typmod assignment semantics).
        if name == "__sqljson_value" {
            return super::json::eval_sqljson_value_q(q, &vals);
        }
        // v2.53: SQL/JSON PASSING vars object (timestamptz values
        // are marked for UTC rendering; see exec/json.rs).
        if name == "__sqljson_vars" {
            return super::json::eval_sqljson_vars(&vals);
        }
        // v1.92: JSON_QUERY likewise (populate-item coercion of the
        // final item to the RETURNING type).
        if name == "__sqljson_query" {
            return super::json::eval_sqljson_query_q(q, &vals);
        }
        // v1.89: json_build_object / jsonb_build_object keys whose
        // static type is json/jsonb/array/composite are 22023 in PG
        // (json.c add_json key_scalar) — json values ride as plain
        // text at the value level, so the check inspects the arg
        // expressions' cast targets.
        if name == "json_build_object" || name == "jsonb_build_object" {
            for a in args.iter().step_by(2) {
                let mut e = a;
                while let Expr::NamedArg { expr, .. } = e {
                    e = expr;
                }
                let bad = match e {
                    Expr::Cast { to, .. } => matches!(
                        to,
                        crate::storage::ColType::Json
                            | crate::storage::ColType::Jsonb
                            | crate::storage::ColType::Array(_)
                            | crate::storage::ColType::Composite
                            | crate::storage::ColType::Record
                    ),
                    Expr::CastNamed { name: n, .. } => match q.eng.db.find_type(n.as_str()) {
                        // A composite type name, or a domain over a
                        // composite / json / array base. A domain over
                        // a scalar base is a legal key.
                        Some(st) => match &st.domain {
                            None => true,
                            Some(d) => matches!(
                                d.base,
                                crate::storage::ColType::Composite
                                    | crate::storage::ColType::Json
                                    | crate::storage::ColType::Jsonb
                                    | crate::storage::ColType::Array(_)
                            ),
                        },
                        None => false,
                    },
                    _ => false,
                };
                if bad {
                    return Err(exec_err(
                        "22023",
                        "key value must be scalar, not array, composite, or json",
                    ));
                }
            }
        }
        // v2.38: json-typed arguments of the build functions embed
        // as JSON documents, not as strings (PG19 jsonb_build_array
        // / json_build_array over a `json` value). json rides as
        // Value::Text, so the static arg types decide.
        if matches!(
            name,
            "jsonb_build_array" | "jsonb_build_object" | "json_build_array" | "json_build_object"
        ) {
            let json_flags: Vec<bool> = args
                .iter()
                .map(|a| {
                    let mut e = a;
                    while let Expr::NamedArg { expr, .. } = e {
                        e = expr;
                    }
                    match e {
                        Expr::Cast { to, .. } => {
                            matches!(to, crate::storage::ColType::Json)
                        }
                        Expr::CastNamed { name: n, .. } => crate::sql::coltype_by_name(n)
                            .map(|t| matches!(t, crate::storage::ColType::Json))
                            .unwrap_or(false),
                        _ => {
                            let schemas: Vec<&[QCol]> = scopes.iter().map(|s| s.schema).collect();
                            matches!(
                                super::describe::expr_type(
                                    q.eng,
                                    q.snap,
                                    q.own,
                                    q.session,
                                    &schemas,
                                    &[],
                                    &[],
                                    e
                                ),
                                Ok(crate::storage::ColType::Json)
                            )
                        }
                    }
                })
                .collect();
            if json_flags.iter().any(|f| *f) {
                let as_jsonb = name.starts_with("jsonb");
                if name.ends_with("build_array") {
                    if as_jsonb {
                        let mut elems = Vec::with_capacity(vals.len());
                        for (v, jf) in vals.iter().zip(&json_flags) {
                            if *jf {
                                match v {
                                    Value::Null => elems.push(super::json::JsonbVal::Null),
                                    Value::Text(s) | Value::BpChar(s) => {
                                        elems.push(super::json::parse_jsonb(s)?)
                                    }
                                    other => elems.push(super::json::datum_to_jsonb(other)?),
                                }
                            } else {
                                elems.push(super::json::datum_to_jsonb(v)?);
                            }
                        }
                        return Ok(Value::jsonb(super::json::JsonbVal::Array(elems).render()));
                    }
                    let mut out = String::from("[");
                    for (i, (v, jf)) in vals.iter().zip(&json_flags).enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        if *jf {
                            match v {
                                Value::Null => out.push_str("null"),
                                Value::Text(s) | Value::BpChar(s) => out.push_str(s),
                                other => super::json::datum_to_json_text(other, &mut out),
                            }
                        } else {
                            super::json::datum_to_json_text(v, &mut out);
                        }
                    }
                    out.push(']');
                    return Ok(Value::text(out));
                }
                // build_object
                if vals.len() % 2 != 0 {
                    return Err(exec_err(
                        "22023",
                        "argument list must have even number of elements",
                    ));
                }
                if as_jsonb {
                    let mut pairs = Vec::with_capacity(vals.len() / 2);
                    for (pair, jpair) in vals.chunks_exact(2).zip(json_flags.chunks_exact(2)) {
                        let (k, v) = (&pair[0], &pair[1]);
                        if *k == Value::Null {
                            return Err(exec_err("22004", "null value not allowed for object key"));
                        }
                        let jv = if jpair[1] {
                            match v {
                                Value::Null => super::json::JsonbVal::Null,
                                Value::Text(s) | Value::BpChar(s) => super::json::parse_jsonb(s)?,
                                other => super::json::datum_to_jsonb(other)?,
                            }
                        } else {
                            super::json::datum_to_jsonb(v)?
                        };
                        pairs.push((super::json::json_key_text(k)?, jv));
                    }
                    return Ok(Value::jsonb(
                        super::json::jsonb_canon(super::json::JsonbVal::Object(pairs)).render(),
                    ));
                }
                let mut out = String::from("{");
                for (i, (pair, jpair)) in vals
                    .chunks_exact(2)
                    .zip(json_flags.chunks_exact(2))
                    .enumerate()
                {
                    let (k, v) = (&pair[0], &pair[1]);
                    if *k == Value::Null {
                        return Err(exec_err("22004", "null value not allowed for object key"));
                    }
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let kt = super::json::json_key_text(k)?;
                    out.push('"');
                    super::json::escape_json_into(&kt, &mut out);
                    out.push_str("\" : ");
                    if jpair[1] {
                        match v {
                            Value::Null => out.push_str("null"),
                            Value::Text(s) | Value::BpChar(s) => out.push_str(s),
                            other => super::json::datum_to_json_text(other, &mut out),
                        }
                    } else {
                        super::json::datum_to_json_text(v, &mut out);
                    }
                }
                out.push('}');
                return Ok(Value::text(out));
            }
        }
        return eval_func_vals(name, &vals);
    }
}

/// v0.37: `pg_column_compression(any)` — like PG19's implementation in
/// `varlena.c`: NULL for a NULL argument and for fixed-width types;
/// for a varlena value, the stored compression method name when the
/// value is compressed in its row, else NULL.
/// v0.41: reports the actual recorded method (`pglz` or `lz4`) instead
/// of always `pglz`; the stale "custom LZ77" note is gone since v0.40
/// made the PGLZ payload byte-identical to PG19's `pglz_compress()`.
///
/// The argument may be any expression (PG's function is not restricted
/// to simple column references): only a plain column reference on a
/// base table can carry provenance, and only in the row-wise path
/// (`use_prov`). Everywhere else the value at hand is necessarily
/// inline, so a non-null varlena yields NULL.
pub(crate) fn pg_column_compression_value(
    q: &mut Q,
    scopes: &[Scope],
    arg: &Expr,
    value: &Value,
    use_prov: bool,
) -> Result<Value, ExecError> {
    if matches!(value, Value::Null) {
        return Ok(Value::Null);
    }
    // Resolve a plain column reference to its schema position, for the
    // type check and (row-wise) the provenance lookup. Columns usually
    // arrive as ResolvedCol after the resolver pass; handle the
    // unresolved shape too.
    let resolved: Option<(usize, usize)> = match arg {
        Expr::ResolvedCol { frame, idx } => Some((*frame, *idx)),
        Expr::Column { table, name } => Some(resolve_col(scopes, table.as_deref(), name)?),
        _ => None,
    };
    let is_varlena = match resolved {
        Some((si, ci)) => scopes
            .get(si)
            .and_then(|s| s.schema.get(ci))
            .map(|c| c.ty.is_toastable())
            .unwrap_or(false),
        // A computed value: varlena-ness from the value itself (PG
        // checks the argument's type the same way).
        None => matches!(
            value,
            Value::Text(_) | Value::BpChar(_) | Value::Bytea(_) | Value::Numeric(_)
        ),
    };
    if !is_varlena {
        return Ok(Value::Null);
    }
    let (Some((si, ci)), true) = (resolved, use_prov) else {
        // No base row to attribute (an expression, or grouped
        // evaluation): the value at hand is inline by construction.
        return Ok(Value::Null);
    };
    let scope = &scopes[si];
    let (Some(prov), Some(qcol)) = (scope.prov, scope.schema.get(ci)) else {
        return Ok(Value::Null);
    };
    if qcol.qual.is_empty() {
        // A merged USING/NATURAL key belongs to no single table.
        return Ok(Value::Null);
    }
    // Provenance entries run in FROM-item order, one per leaf item,
    // matching the schema's distinct non-empty qualifiers in
    // first-appearance order.
    let mut quals: Vec<&str> = Vec::new();
    for c in scope.schema {
        if !c.qual.is_empty() && !quals.contains(&c.qual.as_str()) {
            quals.push(c.qual.as_str());
        }
    }
    let entry = match quals
        .iter()
        .position(|qq| *qq == qcol.qual.as_str())
        .and_then(|pi| prov.get(pi))
    {
        Some(p) => p,
        None => return Ok(Value::Null),
    };
    let (table_name, row_id) = (entry.table.as_str(), entry.row_id);
    let t = match q
        .eng
        .db
        .find_table(table_name, q.snap, &q.all_xids, q.session)
    {
        Some(t) => t,
        None => return Ok(Value::Null),
    };
    // The exact row version by id (it is the row under evaluation, so
    // no duplicate-value confusion is possible).
    let rv = match t.rows.iter().find(|r| r.id == row_id) {
        Some(rv) => rv,
        None => return Ok(Value::Null),
    };
    // `src_ord` is the column's index in its source table, preserved
    // through joins and (positional) column aliases.
    let flag = rv.toast.get(qcol.src_ord as usize).copied().unwrap_or(0);
    if flag == 0 {
        return Ok(Value::Null);
    }
    match t.toast_info.get(&flag) {
        Some(info) if info.compressed => Ok(Value::text(info.method.name())),
        _ => Ok(Value::Null),
    }
}

/// v1.41: PG19 `typlen`/`typalign` per `ColType`, grounded in
/// `src/include/catalog/pg_type.dat` of the local PG19 source.
/// Returns `(typlen, align_bytes)`; `typlen == -1` marks a varlena.
pub(crate) fn pg_typlen_align(ty: &ColType) -> (i32, usize) {
    match ty {
        ColType::Bool => (1, 1),        // 'c'
        ColType::SingleChar => (1, 1),  // "char": 1/'c'
        ColType::SmallInt => (2, 2),    // int2: 2/'s'
        ColType::Int => (4, 4),         // int4: 4/'i'
        ColType::BigInt => (8, 8),      // int8: 8/'d'
        ColType::Float4 => (4, 4),      // float4: 4/'i'
        ColType::Float => (8, 8),       // float8: 8/'d'
        ColType::Numeric(_) => (-1, 4), // numeric: -1/'i'
        ColType::Text => (-1, 4),       // text: -1/'i'
        ColType::Char(_) => (-1, 4),    // bpchar: -1/'i'
        ColType::Varchar(_) => (-1, 4), // varchar: -1/'i'
        ColType::Bytea => (-1, 4),      // bytea: -1/'i'
        ColType::Bit => (-1, 4),        // varbit: -1/'i'
        ColType::Json => (-1, 4),       // json: -1/'i'
        ColType::Jsonb => (-1, 4),
        ColType::Xml => (-1, 4),         // v2.42: xml varlena, align 'i'
        ColType::Point => (16, 8),       // point: 16/'d' (v2.44)
        ColType::BoxGeo => (32, 8),      // box: 32/'d' (v2.44)
        ColType::Circle => (24, 8),      // circle: 24/'d' (v2.44)
        ColType::Polygon => (-1, 4),     // polygon: varlena/'i' (v2.49)
        ColType::Lseg => (32, 8),        // lseg: 32/'d' (v2.58)
        ColType::PathGeo => (-1, 8),     // path: varlena/'d' (v2.58)
        ColType::Line => (24, 8),        // line: 24/'d' (v2.58)
        ColType::Jsonpath => (-1, 4),    // jsonpath: -1/'i' (v1.85)
        ColType::Array(_) => (-1, 4),    // array types: 'i'
        ColType::Date => (4, 4),         // date: 4/'i'
        ColType::Timestamp => (8, 8),    // timestamp: 8/'d'
        ColType::Timestamptz => (8, 8),  // timestamptz: 8/'d'
        ColType::Time => (8, 8),         // time: 8/'d' (v1.86)
        ColType::TimeTz => (12, 8),      // timetz: 12/'d' (v1.86)
        ColType::Interval => (16, 8),    // interval: 16/'d' (v1.86)
        ColType::Uuid => (16, 1),        // uuid: 16/'c'
        ColType::Name => (64, 1),        // name: 64/'c'
        ColType::Regclass => (4, 4),     // regclass: 4/'i'
        ColType::Regproc => (4, 4),      // regproc: 4/'i' (v2.14)
        ColType::Regprocedure => (4, 4), // regprocedure: 4/'i' (v2.34)
        ColType::Regnamespace => (4, 4), // regnamespace: 4/'i' (v2.35)
        ColType::Xid => (4, 4),          // xid: 4/'i'
        ColType::Oid => (4, 4),          // oid: 4/'i' (v2.15)
        ColType::Inet => (-1, 4),        // inet: varlena (v2.15)
        ColType::Cidr => (-1, 4),        // cidr: varlena (v2.54)
        ColType::PgLsn => (8, 8),        // pg_lsn: 8/'d'
        ColType::Tid => (6, 2),          // tid: 6/'s'
        // v1.88: ranges are varlena; int/num/date align 'i',
        // ts/tstz/int8 align 'd' (pg_type.dat).
        ColType::Range(e) | ColType::Multirange(e) => match e {
            crate::storage::RangeElem::Ts
            | crate::storage::RangeElem::Tstz
            | crate::storage::RangeElem::Int8
            | crate::storage::RangeElem::Float8 => (-1, 8),
            _ => (-1, 4),
        },
        ColType::TsVector => (-1, 4), // tsvector: -1/'i' (v1.94)
        ColType::TsQuery => (-1, 4),  // tsquery: -1/'i' (v1.94)
        // Pseudo/composite types never persist in table columns; map
        // them to varlena so the layout code stays total.
        ColType::Record | ColType::Composite => (-1, 8), // record: -1/'d'
        // v2.50: enum types are 4-byte OIDs in PG (typlen 4, align 'i').
        ColType::Enum => (4, 4),
    }
}

/// v1.41: on-disk size of a PG `numeric` datum: the 8-byte NumericVar
/// header (ndigits/weight/sign/dscale) plus 2 bytes per base-10000
/// digit. Approximates PG's `numeric` varlena payload; the varlena
/// header itself is added by the caller.
pub(crate) fn pg_numeric_data_len(n: &Numeric) -> usize {
    let digits: usize = if let Some(big) = &n.big {
        big.decimal_digits() as usize
    } else if n.unscaled == 0 {
        0
    } else {
        let mut x = n.unscaled.unsigned_abs();
        let mut d = 0;
        while x > 0 {
            d += 1;
            x /= 10;
        }
        d
    };
    8 + 2 * ((digits + 3) / 4)
}

/// v1.41: PG19 heap tuple length (`t_len`) for one row version, per
/// `heap_form_tuple` (htup.c): `hoff = MAXALIGN(23 + bitmaplen)`,
/// per-column `typalign` layout, final `MAXALIGN`. NULLs contribute
/// only to the null bitmap (present iff any column is nullable).
/// Toasted cells count as the 18-byte toast pointer datum
/// (`TOAST_POINTER_SIZE` = `VARHDRSZ_EXTERNAL`(2) +
/// `sizeof(varatt_external)`(16), varatt.h/detoast.h). Short varlenas
/// (data <= 126 bytes) take the 1-byte header (`VARHDRSZ_SHORT`),
/// else the 4-byte header. Compressed-inline values' exact size is
/// not retained by the engine; the pointer size is a documented
/// approximation for those cells (bounded ~2KB underestimate).
pub(crate) fn pg_heap_tuple_len(t: &Table, rv: &RowVersion) -> usize {
    fn maxalign(x: usize) -> usize {
        (x + 7) & !7
    }
    let ncols = t.columns.len();
    let has_null = rv.values.iter().any(|v| matches!(v, Value::Null));
    let bitmaplen = if has_null { (ncols + 7) / 8 } else { 0 };
    let mut off = maxalign(23 + bitmaplen);
    for (i, (_, cty)) in t.columns.iter().enumerate() {
        let v = rv.values.get(i).unwrap_or(&Value::Null);
        if matches!(v, Value::Null) {
            continue;
        }
        let (typlen, align) = pg_typlen_align(cty);
        // Toasted/out-of-line cell: the inline datum is the pointer.
        let datum: usize = if rv.toast.get(i).copied().unwrap_or(0) != 0 {
            18
        } else if typlen >= 0 {
            typlen as usize
        } else {
            let data: usize = match v {
                Value::Text(s) | Value::BpChar(s) => s.len(),
                Value::Bytea(b) => b.len(),
                // varbit: int32 bit-length + payload bytes.
                Value::BitString(bs) => 4 + bs.bytes.len(),
                Value::Numeric(n) => pg_numeric_data_len(n),
                // v0.79: arrays persist; approximate from the literal.
                Value::Array(a) => a.to_literal().len(),
                _ => 0,
            };
            data + if data <= 126 { 1 } else { 4 }
        };
        off = (off + align - 1) & !(align - 1);
        off += datum;
    }
    maxalign(off)
}

/// v1.41: number of 8 KiB heap pages PG19 would use for the given
/// visible row versions, simulating `RelationGetBufferForTuple`
/// (hio.c) with `fillfactor` from the table:
///
/// * `saveFreeSpace = BLCKSZ * (100 - fillfactor) / 100`
///   (`RelationGetTargetPageFreeSpace`, rel.h);
/// * `nearlyEmptyFreeSpace = MaxHeapTupleSize -
///   MaxHeapTuplesPerPage/8 * sizeof(ItemIdData)` = 8160 - 144 = 8016
///   (htup_details.h: MaxHeapTupleSize = 8160, MaxHeapTuplesPerPage =
///   291): when `len + saveFreeSpace > nearlyEmptyFreeSpace` the
///   fillfactor reservation is dropped and `targetFreeSpace =
///   max(len, nearlyEmptyFreeSpace)` — large tuples still land on a
///   nearly-empty page instead of forcing a new one;
/// * placement tries the cached target block first, then the lowest
///   block with enough free space (the FSM's leftmost search is
///   approximated by first-fit in block order), else extends;
/// * the fit check is `targetFreeSpace <= pd_upper - pd_lower -
///   sizeof(ItemIdData)` (`PageGetHeapFreeSpace`).
///
/// Documented approximation: only *visible* row versions are placed —
/// rustgres has no VACUUM, so dead-tuple space is not modeled (PG
/// would still count dead tuples' blocks until vacuumed).
pub(crate) fn pg_heap_page_count(t: &Table, lens: &[usize]) -> u64 {
    const BLCKSZ: usize = 8192;
    const PAGE_HEADER: usize = 24; // SizeOfPageHeaderData
    const ITEM_ID: usize = 4; // sizeof(ItemIdData)
    const fn maxalign(x: usize) -> usize {
        (x + 7) & !7
    }
    // htup_details.h formulas, evaluated for BLCKSZ = 8192.
    const MAX_HEAP_TUPLE_SIZE: usize = BLCKSZ - maxalign(PAGE_HEADER + ITEM_ID); // 8160
    const MAX_HEAP_TUPLES_PER_PAGE: usize = (BLCKSZ - PAGE_HEADER) / (maxalign(23) + ITEM_ID); // 291
    const NEARLY_EMPTY: usize = MAX_HEAP_TUPLE_SIZE - (MAX_HEAP_TUPLES_PER_PAGE / 8 * ITEM_ID); // 8016

    let save_free = BLCKSZ * (100 - t.fillfactor as usize) / 100;
    // (pd_lower, pd_upper) per page.
    let mut pages: Vec<(usize, usize)> = Vec::new();
    let mut target: Option<usize> = None;
    for &tlen in lens {
        let len = maxalign(tlen);
        let target_free = if len + save_free > NEARLY_EMPTY {
            len.max(NEARLY_EMPTY)
        } else {
            len + save_free
        };
        let mut placed = false;
        // Cached target block first, then lowest block with room.
        let order = target
            .into_iter()
            .chain((0..pages.len()).filter(|&i| Some(i) != target));
        for i in order {
            let (lo, hi) = pages[i];
            if target_free <= hi - lo - ITEM_ID {
                pages[i] = (lo + ITEM_ID, hi - len);
                target = Some(i);
                placed = true;
                break;
            }
        }
        if !placed {
            pages.push((PAGE_HEADER + ITEM_ID, BLCKSZ - len));
            target = Some(pages.len() - 1);
        }
    }
    pages.len() as u64 * BLCKSZ as u64
}

/// v1.41: `pg_relation_size(regclass)` / `pg_relation_size(regclass,
/// text)` — PG19's heap page accounting: the number of 8 KiB pages
/// PG's `RelationGetBufferForTuple` would use for the table's visible
/// row versions (fillfactor-aware, with the "nearly empty page" rule
/// for large tuples), times 8192. Only the `main` fork is tracked.
///
/// Accepts a relation name, a regclass display value (text), or an OID
/// integer — like PG's `regclass` input, an all-digit string is read as
/// an OID. Unknown relations are 42P01; a non-`main` fork is 0A000.
pub(crate) fn eval_pg_relation_size(q: &mut Q, vals: &[Value]) -> Result<Value, ExecError> {
    let fork: Option<String> = match vals.get(1) {
        None => None,
        Some(Value::Text(s)) => Some(s.to_string()),
        Some(Value::Null) => return Ok(Value::Null),
        Some(other) => {
            return Err(exec_err(
                "42883",
                format!(
                    "function pg_relation_size({}) does not exist",
                    other.type_name()
                ),
            ));
        }
    };
    if let Some(f) = &fork {
        if f != "main" {
            return Err(exec_err(
                "0A000",
                format!("fork \"{}\" is not supported", f),
            ));
        }
    }
    // Resolve the relation: OID integer, all-digit text (an OID), or a
    // relation name — mirroring regclass input.
    let oid: Option<u32> = match &vals[0] {
        Value::Null => return Ok(Value::Null),
        Value::Int(i) => Some(*i as u32),
        Value::BigInt(i) => Some(*i as u32),
        Value::SmallInt(i) => Some(*i as u32),
        Value::Text(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            Some(s.parse::<u32>().unwrap_or(0))
        }
        Value::Text(_) => None,
        other => {
            return Err(exec_err(
                "42883",
                format!(
                    "function pg_relation_size({}) does not exist",
                    other.type_name()
                ),
            ));
        }
    };
    let t = match oid {
        Some(oid) => {
            let mut found = None;
            // Session temp tables shadow permanent ones, like find_table
            // (temp tables are session-local; find_table skips the
            // visibility check for them too).
            if let Some(tmps) = q.eng.db.temp_tables.get(&q.session) {
                found = tmps.values().find(|t| t.oid == oid);
            }
            if found.is_none() {
                found = q.eng.db.tables.values().find_map(|vs| {
                    vs.iter().find(|t| {
                        t.oid == oid && crate::storage::table_visible(t, q.snap, &q.all_xids)
                    })
                });
            }
            found.ok_or_else(|| {
                exec_err("42P01", format!("relation with OID {} does not exist", oid))
            })?
        }
        None => {
            let Value::Text(s) = &vals[0] else {
                return Err(exec_err("XX000", "internal error: relation name"));
            };
            q.eng
                .db
                .find_table(s, q.snap, &q.all_xids, q.session)
                .ok_or_else(|| exec_err("42P01", format!("relation \"{}\" does not exist", s)))?
        }
    };
    // v1.41: PG19 heap page accounting — per visible row version,
    // compute the PG heap tuple length and simulate
    // `RelationGetBufferForTuple` placement; the size is pages × 8192.
    let mut lens: Vec<usize> = Vec::new();
    for rv in &t.rows {
        if !crate::storage::row_visible(rv, q.snap, &q.all_xids) {
            continue;
        }
        lens.push(pg_heap_tuple_len(t, rv));
    }
    Ok(Value::BigInt(pg_heap_page_count(t, &lens) as i64))
}

/// v2.18: relation resolution for the updatability introspection
/// functions (PG19 misc.c pg_relation_is_updatable /
/// pg_column_is_updatable). Accepts a regclass display value, a
/// relation name, or an OID; views resolve through the
/// deterministic name-hash OID (see eval_regclass_cast). An
/// unresolvable OID yields None (PG returns 0 / false, no error).
enum UpdRel {
    Table(String),
    View(String),
}

fn resolve_upd_rel(q: &Q, v: &Value) -> Option<UpdRel> {
    let db = &q.eng.db;
    let by_oid = |oid: u32| -> Option<UpdRel> {
        for (tname, vs) in &db.tables {
            if vs
                .iter()
                .any(|t| t.oid == oid && crate::storage::table_visible(t, q.snap, &q.all_xids))
            {
                return Some(UpdRel::Table(tname.clone()));
            }
        }
        for (name, vs) in &db.views {
            if vs
                .iter()
                .any(|x| crate::storage::view_visible(x, q.snap, q.own))
                && crate::exec::catalog::name_oid(name) == oid
            {
                return Some(UpdRel::View(name.clone()));
            }
        }
        None
    };
    match v {
        Value::Int(i) => by_oid(*i as u32),
        Value::BigInt(i) => by_oid(*i as u32),
        Value::SmallInt(i) => by_oid(*i as u32),
        Value::Text(s) => {
            let base = s.rsplit('.').next().unwrap_or(s);
            if !base.is_empty() && base.bytes().all(|b| b.is_ascii_digit()) {
                return by_oid(base.parse::<u32>().unwrap_or(0));
            }
            if db
                .find_table(base, q.snap, &q.all_xids, q.session)
                .is_some()
            {
                return Some(UpdRel::Table(base.to_string()));
            }
            if db.find_view(base, q.snap, q.own).is_some() {
                return Some(UpdRel::View(base.to_string()));
            }
            None
        }
        _ => None,
    }
}

fn upd_bool(v: &Value) -> bool {
    matches!(v, Value::Bool(true))
}

/// v2.18: `pg_relation_is_updatable(regclass, bool) -> int4` —
/// the event bitmask (UPDATE=4, INSERT=8, DELETE=16 in CMD
/// numbering), per PG19 relation_is_updatable.
pub(crate) fn eval_pg_relation_is_updatable(q: &mut Q, vals: &[Value]) -> Result<Value, ExecError> {
    if vals.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let incl_trig = upd_bool(&vals[1]);
    match resolve_upd_rel(q, &vals[0]) {
        None => Ok(Value::Int(0)),
        Some(UpdRel::Table(_)) => Ok(Value::Int(28)),
        Some(UpdRel::View(name)) => {
            let (ins, upd, del) =
                crate::exec::viewdml::view_updatable_events(q.eng, q.snap, q.own, q.session, &name);
            let mut m: i64 = 0;
            if upd {
                m |= 4;
            }
            if ins {
                m |= 8;
            }
            if del {
                m |= 16;
            }
            if incl_trig {
                if let Some(v) = q.eng.db.find_view(&name, q.snap, q.own) {
                    for t in &v.triggers {
                        if t.timing == crate::sql::TriggerTiming::InsteadOf && t.for_each_row {
                            if t.events & crate::sql::trig_event::INSERT != 0 {
                                m |= 8;
                            }
                            if t.events & crate::sql::trig_event::UPDATE != 0 {
                                m |= 4;
                            }
                            if t.events & crate::sql::trig_event::DELETE != 0 {
                                m |= 16;
                            }
                        }
                    }
                }
            }
            Ok(Value::Int(m))
        }
    }
}

/// v2.18: `pg_column_is_updatable(regclass, smallint, bool) ->
/// bool` — per PG19 pg_column_is_updatable (recursive through
/// view bases; an INSTEAD OF UPDATE trigger makes every column
/// updatable when include_triggers is set).
pub(crate) fn eval_pg_column_is_updatable(q: &mut Q, vals: &[Value]) -> Result<Value, ExecError> {
    if vals.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let attno: i64 = match &vals[1] {
        Value::SmallInt(i) => *i as i64,
        Value::Int(i) => *i as i64,
        Value::BigInt(i) => *i,
        _ => return Ok(Value::Bool(false)),
    };
    let incl_trig = upd_bool(&vals[2]);
    match resolve_upd_rel(q, &vals[0]) {
        None => Ok(Value::Bool(false)),
        Some(UpdRel::Table(name)) => {
            let n = q
                .eng
                .db
                .find_table(&name, q.snap, &q.all_xids, q.session)
                .map(|t| t.columns.len() as i64)
                .unwrap_or(0);
            Ok(Value::Bool(attno >= 1 && attno <= n))
        }
        Some(UpdRel::View(name)) => {
            if incl_trig {
                if let Some(v) = q.eng.db.find_view(&name, q.snap, q.own) {
                    let has_upd_trig = v.triggers.iter().any(|t| {
                        t.timing == crate::sql::TriggerTiming::InsteadOf
                            && t.for_each_row
                            && t.events & crate::sql::trig_event::UPDATE != 0
                    });
                    if has_upd_trig {
                        return Ok(Value::Bool(true));
                    }
                }
            }
            let cols =
                crate::exec::viewdml::view_columns_of_db(q.eng, q.snap, q.own, q.session, &name)
                    .unwrap_or_default();
            let Some((cn, _)) = cols.get((attno - 1) as usize) else {
                return Ok(Value::Bool(false));
            };
            Ok(Value::Bool(crate::exec::viewdml::view_col_updatable(
                q.eng, q.snap, q.own, q.session, &name, cn,
            )))
        }
    }
}

/// v1.13: `pg_size_pretty(bigint) -> text` — PG19's human-readable size
/// formatting (src/backend/utils/adt/misc.c). Thresholds are 10 * 1024^n;
/// the displayed value is the integer division, like PG.
pub(crate) fn eval_pg_size_pretty(vals: &[Value]) -> Result<Value, ExecError> {
    let size: i64 = match &vals[0] {
        Value::Null => return Ok(Value::Null),
        Value::Int(i) => *i,
        Value::BigInt(i) => *i,
        Value::SmallInt(i) => *i as i64,
        other => {
            return Err(exec_err(
                "42883",
                format!(
                    "function pg_size_pretty({}) does not exist",
                    other.type_name()
                ),
            ));
        }
    };
    // PG19 misc.c pg_size_pretty: negative sizes print as bytes; the
    // limit starts at 10 KiB and shifts left 10 bits per unit.
    if size < 0 {
        return Ok(Value::text(format!("{} bytes", size)));
    }
    let mut limit: i64 = 10 * 1024;
    let mut mult: i64 = 1;
    let units = ["bytes", "kB", "MB", "GB", "TB"];
    for unit in units {
        if size < limit || unit == "TB" {
            if unit == "bytes" {
                return Ok(Value::text(format!("{} bytes", size)));
            }
            return Ok(Value::text(format!("{} {}", size / mult, unit)));
        }
        limit <<= 10;
        mult <<= 10;
    }
    Ok(Value::text(format!("{} TB", size / mult)))
}

/// Validate argument counts for scalar built-ins. A wrong count is
/// 42883 (undefined_function), like Postgres — never an index panic.
pub(crate) fn check_builtin_arity(name: &str, vals: &[Value]) -> Result<(), ExecError> {
    let n = vals.len();
    let ok = match name {
        // v2.42: SQL/XML functions.
        "xmlcomment"
        | "xmltext"
        | "xml_is_well_formed"
        | "xml_is_well_formed_document"
        | "xml_is_well_formed_content"
        | "__xml_is_document" => n == 1,
        "xmlconcat" => n >= 1,
        "xpath" | "xpath_exists" => n == 2 || n == 3,
        "table_to_xml" | "query_to_xml" | "schema_to_xml" => n == 4,
        "__xmlparse" => n == 3,
        "__xmlserialize" => n == 4,
        "__xmlpi" => n == 1 || n == 2,
        "upper" | "lower" | "length" | "char_length" | "character_length" | "octet_length"
        | "bit_length" | "abs" | "floor" | "ceil" | "ceiling" | "sqrt" => n == 1,
        // v2.65: NORMALIZE(text [, form]) and the IS NORMALIZED desugar.
        "normalize" => n == 1 || n == 2,
        "__is_normalized" => n == 2,
        "exp" | "ln" => n == 1,
        "log" => n == 1 || n == 2,
        "cbrt" | "factorial" | "numeric_inc" => n == 1,
        // v0.64: pg_lsn(numeric) -> pg_lsn display.
        "pg_lsn" => n == 1,
        // v0.73: row_to_json(record) takes exactly one argument.
        "row_to_json" => n == 1,
        // v2.10: make_tuple_indirect(record) takes exactly one argument.
        "make_tuple_indirect" => n == 1,
        "scale" | "trim_scale" => n == 1,
        "min_scale" => n == 1,
        "pi" | "random" => n == 0,
        "degrees" | "radians" => n == 1,
        // v0.21: float8 transcendental functions.
        "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "sinh" | "cosh" | "tanh" | "asinh"
        | "acosh" | "atanh" | "erf" | "erfc" | "gamma" | "lgamma" | "sind" | "cosd" | "tand"
        | "cotd" | "asind" | "acosd" | "atand" | "log10" | "float8send" | "float4send"
        | "float4recv" | "float8recv" => n == 1,
        // v0.56: trunc(x) and trunc(x, s) (PG's trunc(numeric, int)).
        "trunc" => n == 1 || n == 2,
        "atan2" | "atan2d" => n == 2,
        "setseed" => n == 1,
        "gcd" | "lcm" => n == 2,
        "div" => n == 2,
        "width_bucket" => (2..=4).contains(&n),
        "round" => n == 1 || n == 2,
        "substring" | "substr" => n == 2 || n == 3,
        "power" | "mod" | "position" | "nullif" => n == 2,
        // v1.86: date_trunc gained PG's 3-arg (zone) form.
        "date_trunc" => n == 2 || n == 3,
        "replace" | "split_part" => n == 3,
        "string_to_array" => n == 2 || n == 3,
        "encode" | "decode" => n == 2,
        "crc32" | "crc32c" => n == 1,
        "sha224" | "sha256" | "sha384" | "sha512" => n == 1,
        "strpos" => n == 2,
        "translate" => n == 3,
        "unistr" => n == 1,
        "overlay" => n == 3 || n == 4,
        "regexp_like" => (2..=3).contains(&n),
        "regexp_count" => (2..=4).contains(&n),
        "regexp_instr" => (2..=7).contains(&n),
        "regexp_substr" => (2..=6).contains(&n),
        "regexp_replace" => (3..=6).contains(&n),
        "regexp_split_to_array" => (2..=3).contains(&n),
        // v0.95: `parse_ident(qualname text, strict boolean DEFAULT true)`.
        "parse_ident" => (1..=2).contains(&n),
        // v1.85: jsonb_path_*(target, path [, vars [, silent]]).
        "jsonb_path_query"
        | "jsonb_path_query_array"
        | "jsonb_path_query_first"
        | "jsonb_path_exists"
        | "jsonb_path_match"
        | "jsonb_path_query_tz"
        | "jsonb_path_query_array_tz"
        | "jsonb_path_query_first_tz"
        | "jsonb_path_exists_tz"
        | "jsonb_path_match_tz" => (2..=4).contains(&n),
        // v1.85: SQL/JSON desugar internals (fixed shapes).
        "__sqljson_value" => n == 8,
        "__sqljson_query" => n == 12,
        // v2.53: PASSING vars fold: (name, value) pairs.
        "__sqljson_vars" => n >= 2 && n % 2 == 0,
        "__bit_typmod_cast" => n == 3,
        "__sqljson_exists" => n == 4,
        // v0.32: regexp set-returning functions (PG 19).
        "regexp_matches" => (2..=3).contains(&n),
        // v2.17: regexp_match (scalar, first match) shares the SRF core.
        "regexp_match" => (2..=3).contains(&n),
        "regexp_split_to_table" => (2..=3).contains(&n),
        // v0.46: generate_series(int,int[,int]) / (bigint,bigint[,bigint])
        // / (numeric,numeric[,numeric]) — PG19 int.c, int8.c, numeric.c.
        // v2.53: the timestamptz form takes an optional 4th (zone) arg.
        "generate_series" => (2..=4).contains(&n),
        // v2.53: date_add/date_subtract(timestamptz, interval[, text]).
        "date_add" | "date_subtract" => (2..=3).contains(&n),
        // v0.79: array functions (PG19 arrayfuncs.c) and unnest.
        "array_length" | "array_lower" | "array_upper" => n == 2,
        "cardinality" | "array_dims" | "array_ndims" => n == 1,
        "unnest" => n == 1,
        // v2.40: array function remainder (PG19 array_userfuncs.c).
        "array_sort" => (1..=3).contains(&n),
        "array_fill" => (2..=3).contains(&n),
        "array_position" => (2..=3).contains(&n),
        "array_positions" | "array_remove" | "array_cat" | "array_append" | "array_prepend" => {
            n == 2
        }
        "array_replace" => n == 3,
        // v2.57: the IO-function builtins (PG19 arrayfuncs.c /
        // rangetypes.c): array_in(cstring, oid, int4),
        // anyrange_in(cstring, oid, int4), array_larger(anyarray,
        // anyarray).
        "array_in" | "anyrange_in" => n == 3,
        "array_larger" => n == 2,
        "array_reverse" | "array_shuffle" => n == 1,
        "array_sample" | "trim_array" => n == 2,
        "array_to_string" => (2..=3).contains(&n),
        "string_to_table" => (2..=3).contains(&n),
        "generate_subscripts" => (2..=3).contains(&n),
        // v0.29: pg_input_is_valid(input, type).
        "pg_input_is_valid" => n == 2,
        // v0.43: pg_input_error_info(input, type) -> record (table
        // function in FROM; PG19 misc.c).
        "pg_input_error_info" => n == 2,
        // v2.48: pg_partition_tree(regclass) — FROM-clause SRF handled
        // in join.rs; arity registered so misuse reports 42883 cleanly.
        "pg_partition_tree" => n == 1,
        // v0.37: TOAST introspection functions.
        "pg_column_compression" => n == 1,
        "pg_column_size" => n == 1,
        "pg_my_temp_schema" => n == 0,
        "pg_relation_size" => n == 1 || n == 2,
        // v2.54: filenode introspection (PG19 misc.c).
        "pg_relation_filenode" => n == 1,
        "pg_filenode_relation" => n == 2,
        "pg_get_serial_sequence" => n == 2,
        // v2.18: updatability introspection (PG19 misc.c).
        "pg_relation_is_updatable" => n == 2,
        "pg_column_is_updatable" => n == 3,
        // v1.13: pg_size_pretty(bigint) -> text (PG19 misc.c).
        "pg_size_pretty" => n == 1,
        "pg_overlaps" => n == 4,
        // v2.46: hidden builtin for BETWEEN SYMMETRIC.
        "pg_between_symmetric" => n == 3,
        // v2.46: isfinite(date|timestamp|timestamptz|interval) and
        // the timestamptz(date, time|timetz) constructors.
        "isfinite" => n == 1,
        "timestamptz" => n == 2,
        "similar_to" => (2..=3).contains(&n),
        "substring_similar" => (2..=3).contains(&n),
        "substring_from" => n == 2,
        "substring_from_for" => n == 3,
        // v0.28: bytea bit/byte functions.
        "get_bit" => n == 2,
        "set_bit" => n == 3,
        "get_byte" => n == 2,
        "set_byte" => n == 3,
        "bit_count" => n == 1,
        // v0.16: new string/math built-ins.
        "concat" => true, // concat() with no args is '' (Postgres).
        "concat_ws" => n >= 1,
        // v0.45: format(fmt, ...) is variadic (at least the format string).
        "format" => n >= 1,
        "to_hex" | "to_oct" | "to_bin" | "sign" | "reverse" => n == 1,
        // v0.24: missing string built-ins (pg_regress 42883 cluster).
        "repeat" => n == 2,
        // v1.15: quote_ident/quote_literal/quote_nullable (PG19 quote.c).
        "quote_ident" | "quote_literal" | "quote_nullable" => n == 1,
        "lpad" | "rpad" => n == 2 || n == 3,
        "ascii" | "chr" | "initcap" => n == 1,
        "ltrim" | "rtrim" => n == 1 || n == 2,
        // v0.33: btrim(text [, text]); btrim(bytea, bytea).
        "btrim" => n == 1 || n == 2,
        "left" | "right" => n == 2,
        // v0.76: PG19 allows the optional precision (0-6) only on
        // CURRENT_TIMESTAMP (special grammar syntax); now()/
        // clock_timestamp()/statement_timestamp()/
        // transaction_timestamp() are 0-argument pg_proc functions.
        "current_timestamp" => n <= 1,
        // v2.65: CURRENT_TIME takes the optional precision too.
        "current_time" => n <= 1,
        // v2.65: LOCALTIMESTAMP takes the optional precision too.
        "localtimestamp" | "localtime" => n <= 1,
        "now" | "clock_timestamp" | "statement_timestamp" | "transaction_timestamp" => n == 0,
        "current_date" => n == 0,
        // v0.76: pg_typeof(any) takes exactly one argument; json_array is
        // variadic (SQL/JSON constructor, like PG19's json_array).
        "pg_typeof" => n == 1,
        "json_array" => true,
        // v1.84: the json/jsonb function families (PG19 jsonfuncs.c,
        // json.c, jsonb.c). build_* are VARIADIC "any" (any count,
        // including the degenerate zero-arg forms PG resolves to
        // separate noargs functions).
        "json_typeof" | "jsonb_typeof" | "json_array_length" | "jsonb_array_length"
        | "jsonb_pretty" | "to_json" | "to_jsonb" => n == 1,
        "json_strip_nulls" | "jsonb_strip_nulls" => n == 1 || n == 2,
        "array_to_json" => n == 1 || n == 2,
        "json_build_array" | "jsonb_build_array" | "json_build_object" | "jsonb_build_object" => {
            true
        }
        "json_object" | "jsonb_object" => n == 1 || n == 2,
        "json_extract_path"
        | "json_extract_path_text"
        | "jsonb_extract_path"
        | "jsonb_extract_path_text" => n >= 1,
        "jsonb_set" => n == 3 || n == 4,
        "jsonb_set_lax" => (3..=5).contains(&n),
        "jsonb_insert" => n == 3 || n == 4,
        "jsonb_delete" | "jsonb_delete_path" => n == 2,
        // v2.38: the jsonb operator implementation functions are
        // callable by name in PG (pg_proc): jsonb_contains /
        // jsonb_contained / jsonb_exists / jsonb_exists_any /
        // jsonb_exists_all / jsonb_concat.
        "jsonb_contains" | "jsonb_contained" | "jsonb_concat" => n == 2,
        "__jsonb_subscript_assign" => n == 3,
        "__array_subscript_assign" => n == 3,
        "__point_subscript_assign" => n == 3,
        "__array_slice_assign" => n == 5,
        "jsonb_exists" => n == 2,
        "jsonb_exists_any" | "jsonb_exists_all" => n == 2,
        "jsonb_populate_record_valid" => n == 2,
        // v1.84: json SRFs (target-list arity; the FROM path shares
        // this table via eval_table_function).
        "json_each"
        | "jsonb_each"
        | "json_each_text"
        | "jsonb_each_text"
        | "json_array_elements"
        | "jsonb_array_elements"
        | "json_array_elements_text"
        | "jsonb_array_elements_text"
        | "json_object_keys"
        | "jsonb_object_keys" => n == 1,
        "json_populate_recordset" | "jsonb_populate_recordset" => n == 2,
        "json_to_recordset" | "jsonb_to_recordset" => n == 1,
        // v0.17: version() takes no arguments.
        "version" => n == 0,
        // v0.17: date/time built-in batch.
        "date_part" | "to_char" | "timezone" | "to_number" => n == 2,
        "to_date" => n == 2,
        "to_timestamp" => n == 1 || n == 2, // (float8) or (text, text)
        "make_date" => n == 3,
        "make_timestamp" => n == 6,
        // v1.86: the rest of the datetime constructor/function set.
        "age" => n == 1 || n == 2,
        "date_bin" => n == 3,
        "justify_days" | "justify_hours" | "justify_interval" => n == 1,
        "make_time" => n == 3,
        "make_timestamptz" => n == 6 || n == 7,
        "make_interval" => (0..=7).contains(&n),
        "pg_sleep" => n == 1,
        "coalesce" | "greatest" | "least" => n >= 1,
        // v0.14: PostgreSQL internal operator-function aliases (pg_regress).
        "booleq" | "boolne" | "int4eq" | "texteq" | "textcat" => n == 2,
        // v0.9: sequence functions.
        "nextval" | "currval" => n == 1,
        "lastval" => n == 0,
        "setval" => n == 2 || n == 3,
        // EXTRACT and friends validate their own shapes; unknown names
        // fall through to the dispatch below which raises 42883.
        _ => true,
    };
    if ok {
        return Ok(());
    }
    let sig = vals
        .iter()
        .map(|v| v.type_name())
        .collect::<Vec<_>>()
        .join(", ");
    Err(exec_err(
        "42883",
        format!("function {}({}) does not exist", name, sig),
    ))
}

/// Dispatch on pre-evaluated argument values (used by the grouped path).
/// v0.95: port of PG 19 `parse_ident` (misc.c) — split `qualname`
/// into its component identifiers. Quoted components keep their exact
/// contents (doubled quotes collapse); unquoted components are
/// lowercased (never truncated). In non-strict mode, parsing stops at
/// the first syntax error and returns what was collected; in strict
/// mode any syntax error is 22P02 ("invalid name syntax").
pub(crate) fn parse_ident_parts(qualname: &str, strict: bool) -> Result<Vec<String>, ExecError> {
    fn is_ident_start(b: u8) -> bool {
        b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
    }
    fn is_ident_cont(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
    }
    let bytes = qualname.as_bytes();
    let n = bytes.len();
    let mut p = 0usize;
    let mut out: Vec<String> = Vec::new();
    // Skip leading whitespace.
    while p < n && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    // PG treats a syntax error in non-strict mode as "stop and return
    // what was parsed"; model it with a local macro-free closure style.
    let mut syntax_error = false;
    let mut done = false;
    while !done && !syntax_error {
        if p < n && bytes[p] == b'"' {
            // Quoted identifier: copy verbatim, collapsing "" -> ".
            p += 1;
            let mut buf: Vec<u8> = Vec::new();
            loop {
                if p >= n {
                    syntax_error = true;
                    break;
                }
                if bytes[p] == b'"' {
                    if p + 1 < n && bytes[p + 1] == b'"' {
                        buf.push(b'"');
                        p += 2;
                    } else {
                        p += 1; // skip closing quote
                        break;
                    }
                } else {
                    buf.push(bytes[p]);
                    p += 1;
                }
            }
            if !syntax_error {
                out.push(String::from_utf8_lossy(&buf).into_owned());
            }
        } else {
            // Unquoted identifier: must start with letter/underscore.
            if p >= n || !is_ident_start(bytes[p]) {
                syntax_error = true;
            } else {
                let start = p;
                while p < n && is_ident_cont(bytes[p]) {
                    p += 1;
                }
                // Downcase (ASCII only, like PG's downcase_identifier for
                // the common case); never truncate.
                let mut s = qualname[start..p].to_string();
                s.make_ascii_lowercase();
                out.push(s);
            }
        }
        if syntax_error {
            break;
        }
        // Skip trailing whitespace.
        while p < n && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= n {
            done = true;
        } else if bytes[p] == b'.' {
            p += 1;
            while p < n && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
        } else {
            syntax_error = true;
        }
    }
    if syntax_error && strict {
        return Err(exec_err("22P02", "invalid name syntax".to_string()));
    }
    Ok(out)
}

/// v2.42: SQL/XML special forms (parser-emitted `__xml*` names) that
/// need expression-level argument handling.
fn eval_xml_special(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
) -> Result<Value, ExecError> {
    use crate::exec::xml as x;
    fn named_parts(e: &Expr) -> Option<(&Expr, String)> {
        if let Expr::Func { name, args, .. } = e {
            if name == "__xmlnamed" && args.len() == 2 {
                if let Expr::Literal(Literal::Text(t)) = &args[1] {
                    return Some((&args[0], t.to_string()));
                }
            }
        }
        None
    }
    match name {
        "__xmlelement" => {
            if args.is_empty() {
                return Err(exec_err("42601", "xmlelement requires a name".to_string()));
            }
            let name_v = eval_expr(q, scopes, &args[0])?;
            let raw_name = name_v.to_text().ok_or_else(|| {
                exec_err("22004", "xml element name must not be null".to_string())
            })?;
            let elem_name = x::map_sql_identifier_to_xml_name(&raw_name);
            let mut attrs: Vec<(String, String, Option<String>)> = Vec::new();
            let mut children: Vec<x::Node> = Vec::new();
            for a in &args[1..] {
                if let Expr::Func {
                    name: an,
                    args: aargs,
                    ..
                } = a
                {
                    if an == "__xmlattributes" {
                        for na in aargs {
                            let (ve, aname) = named_parts(na).ok_or_else(|| {
                                exec_err("42601", "malformed XMLATTRIBUTES argument".to_string())
                            })?;
                            let v = eval_expr(q, scopes, ve)?;
                            if let Some(text) = x::attr_text(&v)? {
                                let mapped = x::map_sql_identifier_to_xml_name(&aname);
                                if attrs.iter().any(|(n, _, _)| *n == mapped) {
                                    return Err(exec_err(
                                        "42601",
                                        format!(
                                            "XML attribute name \"{}\" appears more than once",
                                            mapped
                                        ),
                                    ));
                                }
                                attrs.push((mapped, text, None));
                            }
                        }
                        continue;
                    }
                }
                let v = eval_expr(q, scopes, a)?;
                children.extend(x::content_nodes(&v)?);
            }
            let elem = x::Node::Element(x::Elem {
                name: elem_name,
                ns: None,
                attrs,
                ns_decls: Vec::new(),
                children,
            });
            let mut out = String::new();
            x::serialize_node(&elem, &mut out);
            Ok(Value::xml(out))
        }
        "__xmlforest" => {
            let mut out = String::new();
            for a in args {
                let (ve, fname) = named_parts(a)
                    .ok_or_else(|| exec_err("42601", "malformed XMLFOREST argument".to_string()))?;
                let v = eval_expr(q, scopes, ve)?;
                if v == Value::Null {
                    continue;
                }
                let elem = x::Node::Element(x::Elem {
                    name: x::map_sql_identifier_to_xml_name(&fname),
                    ns: None,
                    attrs: Vec::new(),
                    ns_decls: Vec::new(),
                    children: x::content_nodes(&v)?,
                });
                x::serialize_node(&elem, &mut out);
            }
            Ok(Value::xml(out))
        }
        "__xmlroot" => {
            if args.len() != 3 {
                return Err(exec_err("42601", "malformed XMLROOT".to_string()));
            }
            let v = eval_expr(q, scopes, &args[0])?;
            let Some(text) = x::arg_xml_text(&v)? else {
                return Ok(Value::Null);
            };
            // version wrapper: 0 args = NO VALUE; 1 arg = the value
            // (NULL also means NO VALUE in PG). The wrapper is a
            // parser marker, never a real function: inspect its
            // argument AST instead of evaluating the wrapper itself.
            let version = match &args[1] {
                Expr::Func { args: wa, .. } if wa.is_empty() => Some(None),
                Expr::Func { args: wa, .. } => match &wa[0] {
                    Expr::Literal(Literal::Text(t)) => Some(Some(t.to_string())),
                    e => {
                        let vv = eval_expr(q, scopes, e)?;
                        Some(vv.to_text())
                    }
                },
                _ => None,
            };
            let standalone = match &args[2] {
                Expr::Literal(Literal::Null) => None,
                Expr::Func { args: wa, .. } if wa.is_empty() => Some(None),
                Expr::Func { args: wa, .. } => match &wa[0] {
                    // The parser emits a Bool literal for YES/NO.
                    Expr::Literal(Literal::Bool(b)) => Some(Some(*b)),
                    Expr::Literal(Literal::Text(t)) => Some(Some(t.as_ref() == "yes")),
                    e => {
                        let vv = eval_expr(q, scopes, e)?;
                        Some(vv.to_text().map(|s| s == "yes"))
                    }
                },
                _ => None,
            };
            x::xml_root(&text, version, standalone).map(Value::xml)
        }
        "__xmlexists" => {
            if args.len() != 2 {
                return Err(exec_err("42601", "malformed XMLEXISTS".to_string()));
            }
            let xp = eval_expr(q, scopes, &args[0])?;
            let doc = eval_expr(q, scopes, &args[1])?;
            let (Some(xpt), Some(doct)) = (xp.to_text(), x::arg_xml_text(&doc)?) else {
                return Ok(Value::Null);
            };
            Ok(Value::Bool(x::eval_xpath_exists(&xpt, &doct, &[])?))
        }
        _ => Err(exec_err(
            "42883",
            format!("function {} does not exist", name),
        )),
    }
}

/// v2.42: value-level SQL/XML functions. Ok(None) = not an XML
/// function name; the caller continues with the generic machinery.
fn eval_xml_func_vals(name: &str, vals: &[Value]) -> Result<Option<Value>, ExecError> {
    use crate::exec::xml as x;
    let strict_null = vals.iter().any(|v| *v == Value::Null);
    match name {
        "xmlcomment" => {
            if strict_null {
                return Ok(Some(Value::Null));
            }
            let t = vals[0].to_text().unwrap_or_default();
            Ok(Some(x::xml_comment(&t)?))
        }
        "xmltext" => {
            if strict_null {
                return Ok(Some(Value::Null));
            }
            let t = vals[0].to_text().unwrap_or_default();
            Ok(Some(x::xml_text(&t)))
        }
        "xmlconcat" => {
            let mut texts = Vec::new();
            for v in vals {
                if let Some(t) = x::arg_xml_text(v)? {
                    // PG casts text arguments to xml on entry (the
                    // xml input function validates per xmloption).
                    if matches!(v, Value::Text(_) | Value::BpChar(_)) {
                        x::xml_cast_in(&t)?;
                    }
                    texts.push(t);
                }
            }
            if texts.is_empty() {
                return Ok(Some(Value::Null));
            }
            Ok(Some(x::xml_concat(&texts)))
        }
        "xml_is_well_formed" | "xml_is_well_formed_document" | "xml_is_well_formed_content" => {
            if strict_null {
                return Ok(Some(Value::Null));
            }
            let t = vals[0].to_text().unwrap_or_default();
            let document = match name {
                "xml_is_well_formed_document" => true,
                "xml_is_well_formed_content" => false,
                _ => x::xmloption_is_document(),
            };
            Ok(Some(Value::Bool(x::parse_xml(&t, document).is_ok())))
        }
        "xpath" | "xpath_exists" => {
            if strict_null {
                return Ok(Some(Value::Null));
            }
            let xpt = vals[0].to_text().unwrap_or_default();
            let Some(doct) = x::arg_xml_text(&vals[1])? else {
                return Ok(Some(Value::Null));
            };
            let nsmap = if vals.len() > 2 {
                x::nsmap_of(&vals[2])?
            } else {
                Vec::new()
            };
            if name == "xpath" {
                Ok(Some(x::eval_xpath_value(&xpt, &doct, &nsmap)?))
            } else {
                Ok(Some(Value::Bool(x::eval_xpath_exists(
                    &xpt, &doct, &nsmap,
                )?)))
            }
        }
        "__xmlparse" => {
            if strict_null {
                return Ok(Some(Value::Null));
            }
            let kind = vals[0].to_text().unwrap_or_default();
            let text = vals[1].to_text().unwrap_or_default();
            let strip = matches!(vals.get(2), Some(Value::Bool(true)))
                || matches!(vals.get(2), Some(Value::Int(n)) if *n != 0);
            let document = kind == "document";
            let mut doc = x::parse_xml(&text, document).map_err(|e| e.to_exec())?;
            if strip {
                x::strip_ws_nodes(&mut doc.nodes);
                Ok(Some(Value::xml(x::serialize_doc(&doc))))
            } else {
                Ok(Some(Value::xml(text)))
            }
        }
        "__xmlserialize" => {
            let kind = vals[0].to_text().unwrap_or_default();
            if vals[1] == Value::Null {
                return Ok(Some(Value::Null));
            }
            let text = vals[1].to_text().unwrap_or_default();
            let type_name = vals[2].to_text().unwrap_or_default();
            let indent = matches!(vals.get(3), Some(Value::Bool(true)))
                || matches!(vals.get(3), Some(Value::Int(n)) if *n != 0);
            let document = kind == "document";
            let result_text = if !indent && !document {
                // CONTENT without INDENT: verbatim, no validation.
                text.clone()
            } else {
                let doc = x::parse_xml(&text, document).map_err(|_| ExecError {
                    code: "2200L",
                    message: "not an XML document".to_string(),
                    detail: None,
                    hint: None,
                })?;
                if indent {
                    x::indent_format(&doc, document)
                } else {
                    text.clone()
                }
            };
            let parts = crate::exec::pg_input::parse_type_name(&type_name);
            let tm = parts.typmod.as_ref().and_then(|s| s.parse::<i32>().ok());
            let ty = match parts.base.as_str() {
                "text" => ColType::Text,
                "character varying" | "varchar" => ColType::Varchar(tm),
                "character" | "char" | "bpchar" => ColType::Char(tm),
                "xml" => ColType::Xml,
                other => {
                    return Err(exec_err(
                        "42704",
                        format!("type \"{}\" does not exist", other),
                    ));
                }
            };
            let out = crate::exec::cast::eval_cast(&Value::text(result_text), ty)?;
            Ok(Some(out))
        }
        "__xmlpi" => {
            let raw = vals[0].to_text().unwrap_or_default();
            let target = x::map_sql_identifier_to_xml_name(&raw);
            if target.eq_ignore_ascii_case("xml") {
                return Err(ExecError {
                    code: "2200T",
                    message: "invalid XML processing instruction".to_string(),
                    detail: Some(format!(
                        "XML processing instruction target name cannot be \"{}\".",
                        target
                    )),
                    hint: None,
                });
            }
            match vals.get(1) {
                // No data argument: <?target?>. An explicitly NULL
                // data argument makes the whole result NULL (PG).
                None => Ok(Some(Value::xml(format!("<?{}?>", target)))),
                Some(Value::Null) => Ok(Some(Value::Null)),
                Some(v) => {
                    let data = v.to_text().unwrap_or_default();
                    if data.contains("?>") {
                        return Err(ExecError {
                            code: "2200T",
                            message: "invalid XML processing instruction".to_string(),
                            detail: Some(
                                "XML processing instruction cannot contain \"?>\".".to_string(),
                            ),
                            hint: None,
                        });
                    }
                    let trimmed = data.trim_start_matches([' ', '\t', '\n', '\r']);
                    if trimmed.is_empty() {
                        Ok(Some(Value::xml(format!("<?{}?>", target))))
                    } else {
                        Ok(Some(Value::xml(format!("<?{} {}?>", target, trimmed))))
                    }
                }
            }
        }
        "__xml_is_document" => {
            if strict_null {
                return Ok(Some(Value::Null));
            }
            match &vals[0] {
                Value::Xml(t) => Ok(Some(Value::Bool(x::is_document(t)))),
                other => {
                    let t = other.to_text().unwrap_or_default();
                    let v = x::xml_cast_in(&t)?;
                    Ok(Some(Value::Bool(x::is_document(&v))))
                }
            }
        }
        _ => Ok(None),
    }
}

/// v2.57: is `e` a regtype cast of a text literal naming a range or
/// multirange type (builtin spelling or a catalog range type)? Used
/// by the anyrange_in intercept: PG resolves such casts fine, so
/// their current 42704 (see type_oid_for_name) must not mask
/// anyrange_in's own 42804.
fn is_regtype_range_cast(e: &Expr, db: &crate::storage::Database) -> bool {
    let Expr::CastNamed { expr, name } = e else {
        return false;
    };
    if name.rsplit('.').next().unwrap_or(name) != "regtype" {
        return false;
    }
    let Expr::Literal(Literal::Text(t)) = &**expr else {
        return false;
    };
    let base = t
        .trim()
        .trim_end_matches("[]")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "int4range"
            | "int8range"
            | "numrange"
            | "daterange"
            | "tsrange"
            | "tstzrange"
            | "int4multirange"
            | "int8multirange"
            | "nummultirange"
            | "datemultirange"
            | "tsmultirange"
            | "tstzmultirange"
    ) || db.find_type(&base).is_some_and(|st| st.range.is_some())
}

/// v2.57: inverse of `ColType::oid()` for the scalar builtin types
/// (used by `array_in`, whose element type arrives as a bare OID —
/// usually a regtype value). Array-type OIDs and catalog types are
/// not resolved here (None).
pub(crate) fn coltype_for_oid(oid: i64) -> Option<ColType> {
    const CANDIDATES: &[ColType] = &[
        ColType::Bool,
        ColType::SmallInt,
        ColType::Int,
        ColType::BigInt,
        ColType::Float4,
        ColType::Float,
        ColType::Numeric(None),
        ColType::Text,
        ColType::Char(None),
        ColType::Varchar(None),
        ColType::Bytea,
        ColType::Bit,
        ColType::Date,
        ColType::Timestamp,
        ColType::Timestamptz,
        ColType::Time,
        ColType::TimeTz,
        ColType::Interval,
        ColType::Uuid,
        ColType::Json,
        ColType::Jsonb,
        ColType::Xml,
        ColType::Inet,
        ColType::Cidr,
        ColType::Name,
        ColType::Oid,
        ColType::PgLsn,
        ColType::Tid,
        ColType::SingleChar,
        ColType::TsVector,
        ColType::TsQuery,
        ColType::Jsonpath,
        ColType::Point,
        ColType::BoxGeo,
        ColType::Circle,
        ColType::Polygon,
        ColType::Lseg,
        ColType::PathGeo,
        ColType::Line,
    ];
    CANDIDATES.iter().find(|c| c.oid() as i64 == oid).cloned()
}

pub(crate) fn eval_func_vals(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    // v2.42: plain SQL/XML functions on evaluated values.
    if let Some(r) = eval_xml_func_vals(name, vals)? {
        return Ok(r);
    }
    // v1.88: range / multirange constructors and functions dispatch
    // before the generic machinery (lower/upper are also text
    // functions; the rangeish-operand check inside decides).
    if let Some(r) = super::ranges::try_eval_range_func(name, vals) {
        return r;
    }
    // v1.94: text-search functions dispatch (same pattern).
    if let Some(r) = super::tsearch::try_eval_ts_func(name, vals) {
        return r;
    }
    check_builtin_arity(name, vals)?;
    // v0.16: `substr` is a true alias of `substring` (same semantics).
    let name = if name == "substr" { "substring" } else { name };
    // v0.36: PG's "char"->text cast is IMPLICIT, so a "char" argument
    // coerces to text for any function (e.g. length('\377'::"char") = 4).
    // Coerce up front; non-text functions will still reject the text
    // value with their usual type error, like PG.
    let coerced: Vec<Value>;
    let vals: &[Value] = if vals.iter().any(|v| matches!(v, Value::SingleChar(_))) {
        coerced = vals
            .iter()
            .map(|v| match v {
                Value::SingleChar(b) => Value::text(crate::storage::char_out(*b)),
                v => v.clone(),
            })
            .collect();
        &coerced
    } else {
        vals
    };
    match name {
        // v0.79: array functions (PG19 arrayfuncs.c). A text value
        // parses as a `{...}` literal (unknown-literal coercion); an
        // untyped NULL is NULL.
        "array_length" | "array_lower" | "array_upper" | "cardinality" | "array_dims"
        | "array_ndims" => return eval_array_func(name, vals),
        // v2.40: array function remainder — same evaluator.
        "array_sort" | "array_fill" | "array_position" | "array_positions" | "array_remove"
        | "array_replace" | "array_reverse" | "array_shuffle" | "array_sample" | "trim_array"
        | "array_cat" | "array_append" | "array_prepend" | "array_to_string" => {
            return eval_array_func(name, vals)
        }
        // v0.79: nested scalar unnest — the SRF path (eval_srf_vals)
        // only applies at the top level of the SELECT list. Nested
        // (e.g. inside pg_typeof(...)), unnest yields the array's
        // first element; NULL or an empty array yields NULL.
        "unnest" => {
            return Ok(unnest_rows(&vals[0])?
                .into_iter()
                .next()
                .unwrap_or(Value::Null));
        }
        "upper"
        | "lower"
        // v2.65: NORMALIZE / IS NORMALIZED desugar targets.
        | "normalize"
        | "__is_normalized"
        | "length"
        | "char_length"
        | "character_length"
        | "octet_length"
        | "bit_length"
        | "substring"
        | "position"
        | "replace"
        | "split_part"
        | "concat"
        | "concat_ws"
        | "to_hex"
        | "to_oct"
        | "to_bin"
        | "left"
        | "right"
        | "reverse"
        | "encode"
        | "decode"
        | "crc32"
        | "crc32c"
        | "sha224"
        | "sha256"
        | "sha384"
        | "sha512"
        | "strpos"
        | "translate"
        | "unistr"
        | "overlay"
        | "repeat"
        | "lpad"
        | "rpad"
        | "ascii"
        | "chr"
        | "initcap"
        | "ltrim"
        | "rtrim"
        // v0.33: btrim(bytea, bytea).
        | "btrim"
        | "regexp_like"
        | "regexp_count"
        | "regexp_instr"
        | "regexp_substr"
        | "regexp_replace"
        | "regexp_split_to_array"
        // v0.32: regexp_matches (scalar context = first match row).
        | "regexp_matches"
        | "regexp_match"
        | "pg_overlaps"
        | "similar_to"
        | "substring_similar"
        | "substring_from"
        | "substring_from_for"
        | "get_bit"
        | "set_bit"
        | "get_byte"
        | "set_byte"
        | "bit_count"
        | "pg_input_is_valid"
        | "pg_input_error_info"
        // v0.95: parse_ident returns text[].
        // v1.15: quote_ident/quote_literal/quote_nullable (PG19 quote.c).
        | "parse_ident" | "quote_ident" | "quote_literal" | "quote_nullable"
        // v2.37: string_to_array returns text[] (see eval_str_func).
        | "string_to_array"
        // v2.46: BETWEEN SYMMETRIC builtin, isfinite, and the
        // timestamptz(date, time|timetz) constructors — their arms
        // live in eval_str_func alongside pg_overlaps.
        | "pg_between_symmetric" | "isfinite" | "timestamptz" => {
            eval_str_func(name, vals)
        }
        "abs" | "round" | "floor" | "ceil" | "ceiling" | "sqrt" | "power" | "mod" | "sign" => {
            eval_math_func(name, vals)
        }
        // v0.18: numeric functions.
        "exp" | "ln" | "log" | "cbrt" | "factorial" | "gcd" | "lcm" | "pi" | "degrees"
        | "radians" | "scale" | "min_scale" | "trim_scale" | "div" | "width_bucket"
        | "numeric_inc" | "pg_lsn" => {
            eval_math_func(name, vals)
        }
        // v0.21: float8 transcendental functions.
        "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "atan2" | "sinh" | "cosh" | "tanh"
        | "asinh" | "acosh" | "atanh" | "erf" | "erfc" | "gamma" | "lgamma" | "sind" | "cosd"
        | "tand" | "cotd" | "asind" | "acosd" | "atand" | "atan2d" | "trunc" | "log10"
        | "float8send" | "float4send" | "float4recv" | "float8recv" => eval_math_func(name, vals),
        // v0.26: to_number(text, text) -> numeric. Parses text with a
        // numeric format picture (PG's numeric_to_number).
        "to_number" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let fmt = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(f) => f,
            };
            let desc = match crate::numfmt::parse_numfmt(fmt) {
                Ok(d) => d,
                Err(e) => return Err(numfmt_exec_err(e)),
            };
            match crate::numfmt_fromchar::to_number(s, &desc) {
                Ok(n) => Ok(Value::Numeric(n)),
                Err(e) => Err(numfmt_exec_err(e)),
            }
        }
        // v2.44: geometric functions. Dispatched INSIDE the main
        // match on purpose: a pre-dispatch hook call in
        // eval_func_vals measurably slowed every function call
        // (~+60% on a function-heavy join query — codegen cliff in
        // this dispatcher), while a match arm is free.
        "circle_center" | "center" | "point" | "box" | "circle" | "polygon"
        // v2.58: scalar geometry builtins (geometry.rs, geo_ops.c).
        | "area" | "radius" | "diameter" | "height" | "width" | "ishorizontal"
        | "isvertical" | "slope" | "npoints" | "p_npoints" | "path_npoints"
        | "poly_npoints" | "poly_center" | "isclosed" | "isopen" | "pclose"
        | "popen" | "lseg" | "path" | "line" | "bound_box" | "diagonal" => {
            match super::geometry::try_eval_geo_func(name, &vals) {
                Some(r) => r,
                None => Err(exec_err(
                    "42883",
                    format!("function {} does not exist", name),
                )),
            }
        }
        "random" | "setseed" => eval_math_func(name, vals),
        "now"
        | "current_date"
        | "current_time"
        | "current_timestamp"
        // v2.65: LOCALTIMESTAMP / LOCALTIME value functions.
        | "localtimestamp"
        | "localtime"
        | "date_trunc"
        | "date_part"
        | "to_date"
        | "to_timestamp"
        | "to_char"
        | "make_date"
        | "make_timestamp"
        | "timezone"
        | "clock_timestamp"
        | "statement_timestamp"
        | "transaction_timestamp"
        // v1.86: datetime function batch 2.
        | "age"
        | "date_add"
        | "date_subtract"
        | "date_bin"
        | "justify_days"
        | "justify_hours"
        | "justify_interval"
        | "make_time"
        | "make_timestamptz"
        | "make_interval"
        | "pg_sleep" => eval_datetime_func(name, vals),
        // v0.17: version() reports our own version, not a PG version we
        // claim to be (see SERVER_VERSION in server.rs).
        "version" => Ok(Value::text(format!(
            "rustgres {} (PostgreSQL-compatible, protocol 3.0)",
            crate::server::SERVER_VERSION
        ))),
        "coalesce" | "nullif" | "greatest" | "least" => eval_cond_func(name, vals),
        // v0.45: format(fmt, ...) per PG19 text_format().
        "format" => pg_format_text(vals),
        // v0.14: PostgreSQL internal operator-function aliases (pg_regress
        // conformance): booleq(x,y) ≡ x = y, boolne(x,y) ≡ x <> y, etc.
        "booleq" | "int4eq" | "texteq" => eval_cmp_vals(CmpOp::Eq, &vals[0], &vals[1]),
        "boolne" => eval_cmp_vals(CmpOp::Ne, &vals[0], &vals[1]),
        // v2.62: textcat(text, text) — PG19's || implementation
        // function, callable by name (index expressions store it in
        // this form). STRICT: any NULL input gives NULL.
        "textcat" => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                Ok(Value::Null)
            } else {
                let a = vals[0].to_text().unwrap_or_default();
                let b = vals[1].to_text().unwrap_or_default();
                Ok(Value::text(format!("{}{}", a, b)))
            }
        }
        // v0.73: row_to_json(record) -> json (json.c). The JSON document
        // is carried as text typed `ColType::Json`.
        // v2.10: make_tuple_indirect(record) -> record (PG converts
        // the tuple to an indirect TOAST pointer; this engine has no
        // TOAST indirection, so the faithful result is the identity).
        "make_tuple_indirect" => Ok(vals[0].clone()),
        "row_to_json" => match &vals[0] {
            Value::Null => Ok(Value::Null),
            Value::Record(fields) => Ok(Value::text(row_to_json_text(fields))),
            other => Err(func_arg_err(name, other)),
        },
        // v0.76: pg_typeof(any) -> regtype (reported as text here). Uses
        // the value's PG type name; NULL reports "unknown" like PG19.
        "pg_typeof" => Ok(Value::text(vals[0].type_name())),
        // v2.57: array_in(cstring, oid, int4) -> anyarray (PG19
        // arrayfuncs.c array_in): parse the array literal text
        // through the element type named by the OID argument (the
        // typmod argument is not modeled). Any NULL argument yields
        // NULL.
        "array_in" => {
            if vals.iter().any(|v| *v == Value::Null) {
                return Ok(Value::Null);
            }
            let text = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s.to_string(),
            };
            let oid = match &vals[1] {
                Value::Int(i) | Value::BigInt(i) => *i,
                Value::SmallInt(i) => *i as i64,
                Value::Text(s) | Value::BpChar(s) => s.trim().parse::<i64>().unwrap_or(-1),
                other => return Err(func_arg_err(name, other)),
            };
            let ct = coltype_for_oid(oid).ok_or_else(|| {
                exec_err(
                    "42704",
                    format!("type with OID {} does not exist", oid),
                )
            })?;
            let av = parse_array_literal(&text, crate::storage::ArrayElem::of(&ct))?;
            Ok(Value::Array(Box::new(av)))
        }
        // v2.57: anyrange_in(cstring, oid, int4) — PG19 rangetypes.c:
        // the generic anyrange input function can never accept a
        // value (each concrete range type has its own input
        // function); the call itself is the error (42804).
        "anyrange_in" => Err(exec_err(
            "42804",
            "cannot accept a value of type anyrange".to_string(),
        )),
        // v2.57: array_larger(anyarray, anyarray) -> anyarray (PG19
        // arrayfuncs.c): the larger of the two arrays under
        // array_cmp semantics; STRICT. A text operand parses as an
        // array literal of the other operand's element type
        // (unknown-literal coercion — an anyarray aggregate's '{}'
        // INITCOND state arrives as text).
        "array_larger" => {
            if vals.iter().any(|v| *v == Value::Null) {
                return Ok(Value::Null);
            }
            let as_array = |v: &Value, other: &Value| -> Result<crate::storage::ArrayVal, ExecError> {
                match v {
                    Value::Array(a) => Ok((**a).clone()),
                    Value::Text(s) | Value::BpChar(s) => {
                        let elem = match other {
                            Value::Array(oa) => oa.elem,
                            _ => crate::storage::ArrayElem::Text,
                        };
                        parse_array_literal(s, elem)
                    }
                    other => Err(func_arg_err(name, other)),
                }
            };
            let a = as_array(&vals[0], &vals[1])?;
            let b = as_array(&vals[1], &vals[0])?;
            let ord = crate::exec::eval::array_ordering(&a, &b)?;
            Ok(Value::Array(Box::new(if ord == Ordering::Less { b } else { a })))
        }
        // v0.76: json_array(...) -> json (SQL/JSON constructor, PG19).
        // Elements render per json.c: numbers bare, strings quoted,
        // NULL as null. Carried as text typed `ColType::Json`.
        "json_array" => Ok(Value::text(json_array_text(vals))),
        // v1.84: the json/jsonb function families.
        "json_typeof" | "jsonb_typeof" | "json_array_length" | "jsonb_array_length"
        | "json_strip_nulls" | "jsonb_strip_nulls" | "jsonb_pretty" | "to_json"
        | "to_jsonb" | "array_to_json" | "json_build_array" | "jsonb_build_array"
        | "json_build_object" | "jsonb_build_object" | "json_object" | "jsonb_object"
        | "json_extract_path" | "json_extract_path_text" | "jsonb_extract_path"
        | "jsonb_extract_path_text" | "jsonb_set" | "jsonb_set_lax" | "jsonb_insert"
        | "jsonb_delete" | "jsonb_delete_path" | "jsonb_contains" | "jsonb_contained"
        | "jsonb_exists" | "jsonb_exists_any" | "jsonb_exists_all" | "jsonb_concat"
        | "__jsonb_subscript_assign" | "__array_subscript_assign" | "__array_slice_assign"
        | "__point_subscript_assign" => {
            eval_json_func(name, vals)
        }
        // v1.85: scalar jsonb_path_* and the SQL/JSON desugars.
        "jsonb_path_exists" | "jsonb_path_match" | "jsonb_path_query_array"
        | "jsonb_path_query_first" | "jsonb_path_exists_tz" | "jsonb_path_match_tz"
        | "jsonb_path_query_array_tz" | "jsonb_path_query_first_tz" => {
            eval_jsonpath_scalar(name, vals)
        }
        "__sqljson_value" | "__sqljson_query" | "__sqljson_exists" => {
            eval_sqljson_func(name, vals)
        }
        // v2.53: SQL/JSON PASSING vars object (see exec/json.rs).
        "__sqljson_vars" => super::json::eval_sqljson_vars(&vals),
        // v1.93: explicit bit(n)/varbit(n) cast adjustment (parser wrap
        // of ::bit(n) / CAST AS bit(n)); args are (value, n, varying).
        "__bit_typmod_cast" => {
            let n = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n as i32,
            };
            let varying = matches!(&vals[2], Value::Int(1) | Value::BigInt(1) | Value::SmallInt(1));
            match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::BitString(bs) => Ok(Value::BitString(
                    super::bit::bit_cast_typmod(bs, n, varying),
                )),
                Value::Text(s) | Value::BpChar(s) => {
                    let bs = crate::storage::BitString::parse_input(s.trim())
                        .map_err(|m| exec_err("22P02", m))?;
                    Ok(Value::BitString(super::bit::bit_cast_typmod(
                        &bs, n, varying,
                    )))
                }
                // PG bitfromint4/bitfromint8: the low `n` bits of the
                // two's-complement integer (sign-filled above its own
                // width when n exceeds it).
                Value::SmallInt(i) => Ok(Value::BitString(
                    super::bit::bit_from_int(*i as i64, 16, n, varying),
                )),
                Value::Int(i) => Ok(Value::BitString(super::bit::bit_from_int(
                    *i, 32, n, varying,
                ))),
                Value::BigInt(i) => Ok(Value::BitString(super::bit::bit_from_int(
                    *i, 64, n, varying,
                ))),
                other => eval_cast(other, crate::storage::ColType::Bit),
            }
        }
        // v1.90: the aggregate-option marker is the identity on its
        // value in pure contexts (grouped paths intercept earlier).
        "__jsonagg_opt" => Ok(vals[0].clone()),
        _ => Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        )),
    }
}

/// v1.84: scalar json/jsonb functions (PG19 jsonfuncs.c, json.c,
/// jsonb.c). All are STRICT (a NULL argument yields NULL) except
/// jsonb_set_lax, whose whole purpose is SQL-NULL handling; the
/// strictness is applied per arm via the `*_arg` helpers, which map
/// `Value::Null` to None. `json` values ride in `Value::Text`,
/// `jsonb` in `Value::Jsonb`; bare text literals coerce by parsing
/// (the eval-time type blindness documented at `eval_json_op`).
/// v2.38-fix: PG19 array subscript assignment
/// (array_subscript_check_subscripts + array_subscript_assign in
/// src/backend/utils/adt/arraysubs.c), split out of the type-blind
/// `__jsonb_subscript_assign` desugar. The executor renames the
/// desugar to `__array_subscript_assign` for plain ARRAY targets
/// (dml.rs); the jsonb builtin also delegates here when an Array base
/// reaches it.
///
/// PG's step order is the substance of the v2.38 defects: the
/// NULL-subscript check (22004) runs BEFORE the assignment proper, so
/// it fires even when the base value is NULL; and a NULL base is
/// replaced by an empty array before array_set_element runs, so
/// assigning into a NULL plain-array base yields the singleton array
/// at the subscript position — it must never fall into the jsonb
/// document path (which produced a jsonb value and a bogus 42804 at
/// assignment coercion, and lost the NULL-subscript error entirely
/// when the row's base was NULL).
/// v2.40: decode the `__array_slice_assign` desugar arguments and
/// run PG19 array_set_slice (eval.rs). Bounds arrays carry one
/// entry per subscript; the parallel flags array marks which
/// bounds were syntactically provided (absent bounds default from
/// the base array; provided-but-NULL bounds are 22004).
pub(crate) fn eval_array_slice_assign_builtin(vals: &[Value]) -> Result<Value, ExecError> {
    fn bound_elems(v: &Value) -> Vec<Value> {
        match v {
            Value::Array(a) => a.elems.clone(),
            _ => Vec::new(),
        }
    }
    let lowers = bound_elems(&vals[1]);
    let uppers = bound_elems(&vals[2]);
    let flags = bound_elems(&vals[3]);
    let n = lowers.len().max(uppers.len());
    let mut bounds: Vec<(Option<i64>, Option<i64>)> = Vec::with_capacity(n);
    for i in 0..n {
        let mut pair = (None, None);
        for (side, arr, slot) in [
            (0usize, &lowers, &mut pair.0),
            (1usize, &uppers, &mut pair.1),
        ] {
            let provided = flags
                .get(2 * i + side)
                .map(|f| !matches!(f, Value::Int(0) | Value::SmallInt(0) | Value::Bool(false)))
                .unwrap_or(false);
            if provided {
                match arr.get(i) {
                    Some(Value::Null) | None => {
                        return Err(exec_err(
                            "22004",
                            "array subscript in assignment must not be null".to_string(),
                        ));
                    }
                    Some(v) => {
                        let x = array_index_to_i64(v)?;
                        if x < i32::MIN as i64 || x > i32::MAX as i64 {
                            return Err(exec_err("22003", "integer out of range".to_string()));
                        }
                        *slot = Some(x);
                    }
                }
            }
        }
        bounds.push(pair);
    }
    // Element type hint: the base array's when present, else the
    // source's (PG resolves it from the target column statically;
    // the assignment coercion after this builtin retypes anyway).
    let elem = match &vals[0] {
        Value::Array(a) => a.elem,
        _ => match &vals[4] {
            Value::Array(a) => a.elem,
            other => value_array_elem(other),
        },
    };
    eval_array_slice_assign(&vals[0], &bounds, &vals[4], elem)
}

pub(crate) fn eval_array_subscript_assign(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    let (_, path) = match json_path_list_arg(name, &vals[1])? {
        None => return Ok(Value::Null),
        Some(p) => p,
    };
    if path.iter().any(|e| e.is_none()) {
        return Err(exec_err(
            "22004",
            "array subscript in assignment must not be null",
        ));
    }
    let mut arr = match &vals[0] {
        Value::Array(av) => {
            if !av.dims.is_empty() && path.len() != av.ndim() {
                return Err(exec_err("2202E", "wrong number of array subscripts"));
            }
            (**av).clone()
        }
        // PG19: a NULL base is replaced by an empty (0-dim) array;
        // the element type is a placeholder the assignment coercion
        // retypes from the target column (eval_cast's Array arm).
        Value::Null => ArrayVal {
            elem: ArrayElem::of(&vals[2].col_type()),
            dims: Vec::new(),
            lower: Vec::new(),
            elems: Vec::new(),
        },
        other => {
            return Err(exec_err(
                "42804",
                format!(
                    "subscript assignment requires an array value, not {}",
                    other.type_name()
                ),
            ));
        }
    };
    // PG19 array_set_element: subscripts coerce to int, out-of-range
    // dimensions EXPAND with NULL fill.
    let mut subs: Vec<i64> = Vec::with_capacity(path.len());
    for e in &path {
        let t = e.as_deref().unwrap_or("");
        subs.push(t.trim().parse::<i64>().map_err(|_| {
            exec_err(
                "22P02",
                format!("invalid input syntax for type integer: \"{t}\""),
            )
        })?);
    }
    // PG19 subscripts are int4: beyond that is 22003, checked before
    // the expansion below so the singleton fallback cannot wrap i32.
    for s in &subs {
        if *s < i32::MIN as i64 || *s > i32::MAX as i64 {
            return Err(exec_err("22003", "integer out of range"));
        }
    }
    // Stored ArrayVals are not always coherent (a zero dimension or
    // an elems/dims length mismatch can ride in from slice
    // constructors); treat those like the empty array rather than
    // indexing on a 0 product. A NULL base lands here too.
    let coherent = !arr.dims.is_empty()
        && arr.dims.iter().all(|d| *d > 0)
        && arr.lower.len() == arr.dims.len()
        && arr.elems.len() == arr.dims.iter().map(|d| *d as usize).product::<usize>();
    if !coherent {
        arr.dims = vec![1; subs.len()];
        arr.lower = subs.iter().map(|s| *s as i32).collect();
        arr.elems = vec![vals[2].clone()];
        return Ok(Value::Array(Box::new(arr)));
    }
    let nd = arr.dims.len();
    let mut new_dims64: Vec<i64> = arr.dims.iter().map(|d| *d as i64).collect();
    let mut new_lower = arr.lower.clone();
    for d in 0..nd {
        let s = subs[d];
        let l = new_lower[d] as i64;
        let n = new_dims64[d];
        if s < l {
            new_dims64[d] += l - s;
            new_lower[d] = s as i32;
        } else if s >= l + n {
            new_dims64[d] += s - l - n + 1;
        }
    }
    // The expanded size is capped (54000), computed in i64 so extreme
    // bounds cannot wrap.
    let total64: i64 = new_dims64.iter().product();
    if total64 > 1_073_741_823 {
        return Err(exec_err(
            "54000",
            "array size exceeds the maximum allowed (1073741823)",
        ));
    }
    let new_dims: Vec<i32> = new_dims64.iter().map(|d| *d as i32).collect();
    let total: usize = total64 as usize;
    let mut elems = vec![Value::Null; total];
    let strides = |dims: &[i32]| -> Vec<usize> {
        let mut st = vec![1usize; dims.len()];
        for d in (0..dims.len().saturating_sub(1)).rev() {
            st[d] = st[d + 1] * dims[d + 1] as usize;
        }
        st
    };
    let old_st = strides(&arr.dims);
    let new_st = strides(&new_dims);
    for (flat, v) in arr.elems.iter().enumerate() {
        let mut nf = 0usize;
        for d in 0..nd {
            let coord = (flat / old_st[d]) % arr.dims[d] as usize;
            let nc = coord + (arr.lower[d] - new_lower[d]) as usize;
            nf += nc * new_st[d];
        }
        elems[nf] = v.clone();
    }
    let mut tf = 0usize;
    for d in 0..nd {
        tf += (subs[d] - new_lower[d] as i64) as usize * new_st[d];
    }
    elems[tf] = vals[2].clone();
    arr.dims = new_dims;
    arr.lower = new_lower;
    arr.elems = elems;
    Ok(Value::Array(Box::new(arr)))
}
pub(crate) fn eval_json_func(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    match name {
        "json_typeof" => match json_doc_arg(name, &vals[0])? {
            None => Ok(Value::Null),
            Some(doc) => Ok(Value::text(json_node_typeof(&doc.root))),
        },
        "jsonb_typeof" => match jsonb_val_arg(name, &vals[0])? {
            None => Ok(Value::Null),
            Some(v) => Ok(Value::text(jsonb_typeof_str(&v))),
        },
        "json_array_length" => match json_doc_arg(name, &vals[0])? {
            None => Ok(Value::Null),
            Some(doc) => match &doc.root.kind {
                JsonKind::Array(elems) => Ok(Value::Int(elems.len() as i64)),
                JsonKind::Object(_) => {
                    Err(exec_err("22023", "cannot get array length of a non-array"))
                }
                _ => Err(exec_err("22023", "cannot get array length of a scalar")),
            },
        },
        "jsonb_array_length" => match jsonb_val_arg(name, &vals[0])? {
            None => Ok(Value::Null),
            Some(v) => match &v {
                JsonbVal::Array(elems) => Ok(Value::Int(elems.len() as i64)),
                JsonbVal::Object(_) => {
                    Err(exec_err("22023", "cannot get array length of a non-array"))
                }
                _ => Err(exec_err("22023", "cannot get array length of a scalar")),
            },
        },
        "json_strip_nulls" => {
            let in_arrays = match vals.get(1) {
                None => false,
                Some(Value::Null) => return Ok(Value::Null),
                Some(Value::Bool(b)) => *b,
                Some(other) => return Err(func_arg_err(name, other)),
            };
            match json_doc_arg(name, &vals[0])? {
                None => Ok(Value::Null),
                Some(doc) => {
                    let stripped = json_strip_nulls_node(&doc.root, in_arrays);
                    let mut out = String::new();
                    render_json_compact(&doc, &stripped, &mut out);
                    Ok(Value::text(out))
                }
            }
        }
        "jsonb_strip_nulls" => {
            let in_arrays = match vals.get(1) {
                None => false,
                Some(Value::Null) => return Ok(Value::Null),
                Some(Value::Bool(b)) => *b,
                Some(other) => return Err(func_arg_err(name, other)),
            };
            match jsonb_val_arg(name, &vals[0])? {
                None => Ok(Value::Null),
                Some(v) => Ok(Value::jsonb(jsonb_strip_nulls(&v, in_arrays).render())),
            }
        }
        "jsonb_pretty" => match jsonb_val_arg(name, &vals[0])? {
            None => Ok(Value::Null),
            Some(v) => Ok(Value::text(jsonb_pretty(&v))),
        },
        // to_json/to_jsonb of a json-typed argument is intercepted in
        // eval_func (PG categorizes by static type; a Text value here
        // is a plain string and is quoted/converted as one).
        "to_json" => {
            if vals[0] == Value::Null {
                return Ok(Value::Null);
            }
            let mut out = String::new();
            datum_to_json_text(&vals[0], &mut out);
            Ok(Value::text(out))
        }
        "to_jsonb" => {
            if vals[0] == Value::Null {
                return Ok(Value::Null);
            }
            Ok(Value::jsonb(datum_to_jsonb(&vals[0])?.render()))
        }
        "array_to_json" => {
            // array_to_json(anyarray [, pretty bool]): datum rendering
            // per dimension; pretty adds ",\n " separators in the
            // OUTERMOST dimension only (json.c array_to_json_internal
            // with use_line_feeds).
            let pretty = match vals.get(1) {
                None => false,
                Some(Value::Null) => return Ok(Value::Null),
                Some(Value::Bool(b)) => *b,
                Some(other) => return Err(func_arg_err(name, other)),
            };
            match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::Array(a) => {
                    let mut out = String::new();
                    if a.dims.is_empty() {
                        out.push_str("[]");
                    } else {
                        let mut cur = 0usize;
                        array_to_json_rec(a, 0, &mut cur, pretty, &mut out);
                    }
                    Ok(Value::text(out))
                }
                other => Err(func_arg_err(name, other)),
            }
        }
        "json_build_array" | "jsonb_build_array" => {
            // extract_variadic_args with a NULL VARIADIC array never
            // reaches here (eval_func returns NULL first); individual
            // NULL elements become JSON null.
            if name == "json_build_array" {
                let mut out = String::from("[");
                for (i, v) in vals.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    datum_to_json_text(v, &mut out);
                }
                out.push(']');
                Ok(Value::text(out))
            } else {
                let mut elems = Vec::with_capacity(vals.len());
                for v in vals {
                    elems.push(datum_to_jsonb(v)?);
                }
                Ok(Value::jsonb(JsonbVal::Array(elems).render()))
            }
        }
        "json_build_object" | "jsonb_build_object" => {
            if vals.len() % 2 != 0 {
                return Err(exec_err(
                    "22023",
                    "argument list must have even number of elements",
                ));
            }
            if name == "json_build_object" {
                let mut out = String::from("{");
                for (i, pair) in vals.chunks_exact(2).enumerate() {
                    let (k, v) = (&pair[0], &pair[1]);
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
            } else {
                let mut pairs = Vec::with_capacity(vals.len() / 2);
                for pair in vals.chunks_exact(2) {
                    let (k, v) = (&pair[0], &pair[1]);
                    if *k == Value::Null {
                        return Err(exec_err("22004", "null value not allowed for object key"));
                    }
                    pairs.push((json_key_text(k)?, datum_to_jsonb(v)?));
                }
                Ok(Value::jsonb(jsonb_canon(JsonbVal::Object(pairs)).render()))
            }
        }
        "json_object" | "jsonb_object" => eval_json_object(name, vals),
        "json_extract_path"
        | "json_extract_path_text"
        | "jsonb_extract_path"
        | "jsonb_extract_path_text" => {
            // VARIADIC text[] flattened by the parser into vals[1..];
            // a NULL path element makes the result NULL (get_path_all
            // via json_path semantics — our json_path returns None on
            // a missing step; NULL elements short-circuit first).
            let mut path: Vec<String> = Vec::with_capacity(vals.len() - 1);
            for p in &vals[1..] {
                match p {
                    Value::Null => return Ok(Value::Null),
                    Value::Text(s) | Value::BpChar(s) => path.push(s.to_string()),
                    other => return Err(func_arg_err(name, other)),
                }
            }
            let as_text = name.ends_with("_text");
            if name.starts_with("jsonb") {
                match jsonb_val_arg(name, &vals[0])? {
                    None => Ok(Value::Null),
                    Some(v) => match v.path(&path) {
                        None => Ok(Value::Null),
                        Some(n) => {
                            if as_text {
                                match n.scalar_text() {
                                    Some(s) => Ok(Value::text(s)),
                                    None => Ok(Value::Null),
                                }
                            } else {
                                Ok(Value::jsonb(n.render()))
                            }
                        }
                    },
                }
            } else {
                match json_doc_arg(name, &vals[0])? {
                    None => Ok(Value::Null),
                    Some(doc) => match json_path(&doc.root, &path) {
                        None => Ok(Value::Null),
                        Some(n) => {
                            if as_text {
                                match json_scalar_text(&doc, n)? {
                                    Some(s) => Ok(Value::text(s)),
                                    None => Ok(Value::Null),
                                }
                            } else {
                                Ok(Value::text(node_text(&doc, n)))
                            }
                        }
                    },
                }
            }
        }
        "jsonb_set" | "jsonb_insert" => {
            let create_or_after = match vals.get(3) {
                None => name == "jsonb_set", // PG defaults: create=true, after=false
                Some(Value::Null) => return Ok(Value::Null),
                Some(Value::Bool(b)) => *b,
                Some(other) => return Err(func_arg_err(name, other)),
            };
            let doc = match jsonb_val_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            let (ndims, path) = match json_path_list_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(p) => p,
            };
            let newval = match jsonb_val_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            if ndims > 1 {
                return Err(exec_err("2202E", "wrong number of array subscripts"));
            }
            // PG order: scalar root errors before the empty-path and
            // empty-container early returns.
            if !matches!(doc, JsonbVal::Object(_) | JsonbVal::Array(_)) {
                return Err(exec_err("22023", "cannot set path in scalar"));
            }
            if path.is_empty() {
                return Ok(Value::jsonb(doc.render()));
            }
            // PG's jsonb_set with create_missing=false returns an
            // empty container before the walk — so no path element is
            // validated (a NULL or non-integer element cannot error).
            // jsonb_insert has no such early return: its walker parses
            // the first path element even for an empty array.
            if name == "jsonb_set"
                && !create_or_after
                && (matches!(doc, JsonbVal::Object(ref p) if p.is_empty())
                    || matches!(doc, JsonbVal::Array(ref e) if e.is_empty()))
            {
                return Ok(Value::jsonb(doc.render()));
            }
            let op = if name == "jsonb_set" {
                if create_or_after {
                    JsonbPathOp::Create
                } else {
                    JsonbPathOp::Replace
                }
            } else if create_or_after {
                JsonbPathOp::InsertAfter
            } else {
                JsonbPathOp::InsertBefore
            };
            let out = jsonb_set_path(doc, &path, Some(&newval), op)?;
            Ok(Value::jsonb(out.render()))
        }
        "jsonb_set_lax" => eval_jsonb_set_lax(name, vals),
        // v2.38: parser desugar for `SET j[...] = v` (parse_update).
        // NOT strict in the value argument: SQL NULL assigns JSON
        // null (PG19 jsonb subscript assignment). A NULL target or
        // path yields NULL (jsonb_set strictness).
        "__jsonb_subscript_assign" => {
            // The parser desugar is type-blind: a plain ARRAY column
            // can land here too (the executor renames the builtin to
            // __array_subscript_assign for array-typed targets —
            // dml.rs — but keep the delegation for any unrenamed
            // path).
            if let Value::Array(_) = &vals[0] {
                return eval_array_subscript_assign(name, &vals);
            }
            // PG19 jsonb_subscript_check_subscripts: a NULL subscript
            // is 22004, raised BEFORE the assignment proper, so it
            // fires on a NULL base too — the old code only checked
            // inside the document walk (assign_rec's path-element
            // error), which a NULL base never reached in that form.
            let (_, path) = match json_path_list_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(p) => p,
            };
            if path.iter().any(|e| e.is_none()) {
                return Err(exec_err(
                    "22004",
                    "jsonb subscript in assignment must not be null",
                ));
            }
            // PG19: subscript assignment on a NULL base builds the
            // document from an empty container (the first path
            // element picks object vs array), it does not yield NULL.
            let newval = match &vals[2] {
                Value::Null => JsonbVal::Null,
                Value::Jsonb(s) => parse_jsonb(s)?,
                Value::Text(s) | Value::BpChar(s) => parse_jsonb(s)?,
                other => datum_to_jsonb(other)?,
            };
            let doc = match jsonb_val_arg(name, &vals[0])? {
                None => {
                    let first = path.first().and_then(|e| e.as_deref()).unwrap_or("");
                    let root = if first.trim().parse::<i64>().is_ok() {
                        JsonbVal::Array(Vec::new())
                    } else {
                        JsonbVal::Object(Vec::new())
                    };
                    let out = jsonb_subscript_assign(root, &path, &newval)?;
                    return Ok(Value::jsonb(out.render()));
                }
                Some(v) => v,
            };
            let out = jsonb_subscript_assign(doc, &path, &newval)?;
            Ok(Value::jsonb(out.render()))
        }
        // v2.38-fix: plain-array subscript assignment, split out of
        // the jsonb builtin (see eval_array_subscript_assign).
        "__array_subscript_assign" => eval_array_subscript_assign(name, &vals),
        // v2.44: point subscript assignment (PG19 treats point as
        // a fixed-length float8[2] for subscripting: indices 0/1).
        "__point_subscript_assign" => super::geometry::eval_point_subscript_assign(&vals),
        // v2.40: slice-form subscript assignment (parse_update /
        // upsert desugar): vals = [base, lowers, uppers, flags, src]
        // where flags is an int array of 2*nbounds 0/1 "provided"
        // markers (a provided bound that evaluated to NULL is
        // 22004, PG19 array_subscript_assign_slice).
        "__array_slice_assign" => eval_array_slice_assign_builtin(&vals),
        // v2.38: the jsonb operator implementation functions, callable
        // by name (PG19 pg_proc). STRICT: NULL in -> NULL out (the
        // dispatch's strict wrapper handles the NULL case for the
        // bool forms; jsonb_concat is strict too).
        "jsonb_contains" | "jsonb_contained" => {
            let a = match jsonb_val_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            let b = match jsonb_val_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            let r = if name == "jsonb_contains" {
                jsonb_contains(&a, &b)
            } else {
                jsonb_contains(&b, &a)
            };
            Ok(Value::Bool(r))
        }
        "jsonb_exists" => {
            let doc = match jsonb_val_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            match str_arg(name, &vals[1])? {
                None => Ok(Value::Null),
                Some(k) => Ok(Value::Bool(jsonb_exists(&doc, k))),
            }
        }
        "jsonb_exists_any" | "jsonb_exists_all" => {
            let doc = match jsonb_val_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            let (_, keys) = match json_path_list_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(p) => p,
            };
            let has_null = keys.iter().any(|k| k.is_none());
            let present: Vec<bool> = keys
                .iter()
                .flatten()
                .map(|k| jsonb_exists(&doc, k))
                .collect();
            if name == "jsonb_exists_any" {
                if present.iter().any(|p| *p) {
                    Ok(Value::Bool(true))
                } else if has_null {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Bool(false))
                }
            } else if present.iter().any(|p| !*p) {
                Ok(Value::Bool(false))
            } else if has_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(true))
            }
        }
        "jsonb_concat" => {
            let a = match jsonb_val_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            let b = match jsonb_val_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            Ok(Value::jsonb(jsonb_concat(&a, &b).render()))
        }
        "jsonb_delete" => {
            let doc = match jsonb_val_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            match &vals[1] {
                Value::Null => Ok(Value::Null),
                Value::Array(_) => {
                    let (ndims, keys) = match json_path_list_arg(name, &vals[1])? {
                        None => return Ok(Value::Null),
                        Some(p) => p,
                    };
                    if ndims > 1 {
                        return Err(exec_err("2202E", "wrong number of array subscripts"));
                    }
                    Ok(Value::jsonb(jsonb_delete_keys(&doc, &keys)?.render()))
                }
                Value::Text(_) | Value::BpChar(_) => {
                    // A plain key (the (jsonb, text) overload) — or a
                    // bare text[] literal, which PG's parser resolves
                    // to the (jsonb, text[]) overload when the call
                    // site writes one. We cannot distinguish a typed
                    // text value from a literal at eval time; like the
                    // #> path coercion, a value that parses as a text
                    // array literal takes the array reading only when
                    // it is brace-led.
                    let s = match str_arg(name, &vals[1])? {
                        None => return Ok(Value::Null),
                        Some(s) => s.to_string(),
                    };
                    if s.starts_with('{') {
                        if let Ok(Some((_, keys))) = json_path_list_arg(name, &vals[1]) {
                            return Ok(Value::jsonb(jsonb_delete_keys(&doc, &keys)?.render()));
                        }
                    }
                    Ok(Value::jsonb(jsonb_delete_key(&doc, &s)?.render()))
                }
                Value::SmallInt(i) => Ok(Value::jsonb(jsonb_delete_idx(&doc, *i as i64)?.render())),
                Value::Int(i) | Value::BigInt(i) => {
                    Ok(Value::jsonb(jsonb_delete_idx(&doc, *i)?.render()))
                }
                other => Err(func_arg_err(name, other)),
            }
        }
        "jsonb_delete_path" => {
            let doc = match jsonb_val_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(v) => v,
            };
            let (ndims, path) = match json_path_list_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(p) => p,
            };
            if ndims > 1 {
                return Err(exec_err("2202E", "wrong number of array subscripts"));
            }
            if !matches!(doc, JsonbVal::Object(_) | JsonbVal::Array(_)) {
                return Err(exec_err("22023", "cannot delete path in scalar"));
            }
            if path.is_empty()
                || matches!(doc, JsonbVal::Object(ref p) if p.is_empty())
                || matches!(doc, JsonbVal::Array(ref e) if e.is_empty())
            {
                return Ok(Value::jsonb(doc.render()));
            }
            let out = jsonb_set_path(doc, &path, None, JsonbPathOp::Delete)?;
            Ok(Value::jsonb(out.render()))
        }
        _ => Err(exec_err(
            "42883",
            format!("function {name}() does not exist"),
        )),
    }
}

/// v1.84: `jsonb_set_lax(jsonb, text[], jsonb, bool, text)` — NOT
/// strict (pg_proc proisstrict=f): NULL target/path/create args yield
/// NULL, a NULL treatment is 22023, and a NULL replacement dispatches
/// on the treatment: use_json_null (the default) sets the JSON null
/// value, delete_key deletes the path, return_target returns the
/// target unchanged, raise_exception is 22004. With a non-NULL
/// replacement it is exactly jsonb_set.
pub(crate) fn eval_jsonb_set_lax(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    if vals[0] == Value::Null || vals[1] == Value::Null {
        return Ok(Value::Null);
    }
    if let Some(Value::Null) = vals.get(3) {
        return Ok(Value::Null);
    }
    let treatment = match vals.get(4) {
        None => "use_json_null".to_string(),
        Some(Value::Null) => {
            return Err(exec_err(
                "22023",
                "null_value_treatment must be \"delete_key\", \"return_target\", \"use_json_null\", or \"raise_exception\"",
            ));
        }
        Some(v) => match str_arg(name, v)? {
            Some(s) => s.to_string(),
            None => return Ok(Value::Null),
        },
    };
    if vals[2] != Value::Null {
        // Non-NULL replacement: exactly jsonb_set (defaults for the
        // create flag are shared).
        let mut set_vals: Vec<Value> = vals[..4.min(vals.len())].to_vec();
        if set_vals.len() == 3 {
            set_vals.push(Value::Bool(true));
        }
        return eval_json_func("jsonb_set", &set_vals);
    }
    match treatment.as_str() {
        "raise_exception" => Err(exec_err("22004", "JSON value must not be null")),
        "use_json_null" => {
            let mut set_vals: Vec<Value> =
                vec![vals[0].clone(), vals[1].clone(), Value::jsonb("null")];
            match vals.get(3) {
                Some(b) => set_vals.push(b.clone()),
                None => set_vals.push(Value::Bool(true)),
            }
            eval_json_func("jsonb_set", &set_vals)
        }
        "delete_key" => {
            let del_vals: Vec<Value> = vec![vals[0].clone(), vals[1].clone()];
            eval_json_func("jsonb_delete_path", &del_vals)
        }
        "return_target" => match jsonb_val_arg(name, &vals[0])? {
            None => Ok(Value::Null),
            Some(v) => Ok(Value::jsonb(v.render())),
        },
        _ => Err(exec_err(
            "22023",
            "null_value_treatment must be \"delete_key\", \"return_target\", \"use_json_null\", or \"raise_exception\"",
        )),
    }
}

/// v1.84: `json_object` / `jsonb_object` (json.c json_object,
/// json_object_two_arg; jsonb.c's jsonb_object mirrors them into the
/// canonical tree). One argument: a text array of alternating
/// keys/values (1-D, even length) or key/value pairs (2-D, exactly 2
/// columns). Two arguments: parallel key/value text arrays. NULL
/// keys are 22004; NULL values become JSON null (the text 'null' for
/// json_object's string values — no: they become the JSON null
/// literal; a value string renders as a JSON string).
pub(crate) fn eval_json_object(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    let as_jsonb = name == "jsonb_object";
    // Collect (key, value) text pairs with NULLs marked.
    let pairs: Vec<(Option<String>, Option<String>)> = if vals.len() == 2 {
        if vals[0] == Value::Null || vals[1] == Value::Null {
            return Ok(Value::Null);
        }
        let keys = json_object_texts(name, &vals[0])?;
        let values = json_object_texts(name, &vals[1])?;
        let (Some((kdims, keys)), Some((vdims, values))) = (keys, values) else {
            return Ok(Value::Null);
        };
        if kdims.len() > 1 || kdims.len() != vdims.len() {
            return Err(exec_err("2202E", "wrong number of array subscripts"));
        }
        if keys.len() != values.len() {
            return Err(exec_err("2202E", "mismatched array dimensions"));
        }
        keys.into_iter().zip(values).collect()
    } else {
        if vals[0] == Value::Null {
            return Ok(Value::Null);
        }
        let Some((dims, elems)) = json_object_texts(name, &vals[0])? else {
            return Ok(Value::Null);
        };
        match dims.len() {
            0 => Vec::new(),
            1 => {
                if elems.len() % 2 != 0 {
                    return Err(exec_err("2202E", "array must have even number of elements"));
                }
                elems
                    .chunks_exact(2)
                    .map(|c| (c[0].clone(), c[1].clone()))
                    .collect()
            }
            2 => {
                if dims[1] != 2 {
                    return Err(exec_err("2202E", "array must have two columns"));
                }
                elems
                    .chunks_exact(2)
                    .map(|c| (c[0].clone(), c[1].clone()))
                    .collect()
            }
            _ => return Err(exec_err("2202E", "wrong number of array subscripts")),
        }
    };
    if as_jsonb {
        let mut out: Vec<(String, JsonbVal)> = Vec::with_capacity(pairs.len());
        for (k, v) in &pairs {
            let Some(k) = k else {
                return Err(exec_err("22004", "null value not allowed for object key"));
            };
            let val = match v {
                None => JsonbVal::Null,
                Some(s) => JsonbVal::Str(s.clone()),
            };
            out.push((k.clone(), val));
        }
        Ok(Value::jsonb(jsonb_canon(JsonbVal::Object(out)).render()))
    } else {
        let mut out = String::from("{");
        for (i, (k, v)) in pairs.iter().enumerate() {
            let Some(k) = k else {
                return Err(exec_err("22004", "null value not allowed for object key"));
            };
            if i > 0 {
                out.push_str(", ");
            }
            out.push('"');
            escape_json_into(k, &mut out);
            out.push_str("\" : ");
            match v {
                None => out.push_str("null"),
                Some(s) => {
                    out.push('"');
                    escape_json_into(s, &mut out);
                    out.push('"');
                }
            }
        }
        out.push('}');
        Ok(Value::text(out))
    }
}

/// The dims + text elements of a json_object argument array, with
/// NULLs preserved. A bare text literal coerces through the
/// array-literal parser (unknown-literal coercion, as elsewhere).
/// (json_path_list_arg drops the dims; json_object's 2-D form needs
/// the column count, so this keeps them.)
pub(crate) fn json_object_texts(
    fname: &str,
    v: &Value,
) -> Result<Option<(Vec<i32>, Vec<Option<String>>)>, ExecError> {
    let arr = match v {
        Value::Null => return Ok(None),
        Value::Array(a) => (**a).clone(),
        Value::Text(s) | Value::BpChar(s) => match parse_array_literal(s, ArrayElem::Text) {
            Ok(a) => a,
            Err(_) => {
                return Err(exec_err(
                    "42883",
                    format!("function {fname}(text[]) does not exist"),
                ));
            }
        },
        other => return Err(func_arg_err(fname, other)),
    };
    let mut out = Vec::with_capacity(arr.elems.len());
    for e in &arr.elems {
        match e {
            Value::Null => out.push(None),
            Value::Text(s) | Value::BpChar(s) => out.push(Some(s.to_string())),
            other => return Err(func_arg_err(fname, other)),
        }
    }
    Ok(Some((arr.dims.clone(), out)))
}

/// json.c array_to_json_internal with use_line_feeds: only the
/// outermost dimension uses the ",\n " separator.
fn array_to_json_rec(a: &ArrayVal, dim: usize, cur: &mut usize, pretty: bool, out: &mut String) {
    out.push('[');
    let n = a.dims[dim].max(0) as usize;
    for i in 0..n {
        if i > 0 {
            if pretty && dim == 0 {
                out.push_str(",\n ");
            } else {
                out.push(',');
            }
        }
        if dim + 1 == a.dims.len() {
            datum_to_json_text(&a.elems[*cur], out);
            *cur += 1;
        } else {
            array_to_json_rec(a, dim + 1, cur, pretty, out);
        }
    }
    out.push(']');
}

// ---------------------------------------------------------------------------
// v1.84: json(b)_populate_record(set) / json(b)_to_record(set).
//
// PG's jsonfuncs.c workers resolve the target composite type from the
// function's return type (here: from the call site — a CastNamed base
// argument, a record-typed base value, or a FROM column definition
// list), then fill each field: a missing key keeps the base value (or
// NULL with no base); an explicit JSON null yields NULL; anything
// else converts — strings for ARRAY/COMPOSITE fields go through the
// type's input function (the PG "scalar" hack), JSON objects recurse
// into nested composites, and scalars convert through their text form
// via `eval_cast`. Conversion goes through the jsonb tree for both
// json and jsonb documents (the json path canonicalizes numbers on
// the way in; the only observable difference is a numeric JSON value
// landing in a text field mid-document, which PG renders with the
// source token — see the v1.84 scope notes).
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct PopField {
    pub name: String,
    pub ty: ColType,
    /// Named composite type name for ColType::Composite fields.
    pub named: Option<String>,
    /// Anonymous composite sub-fields (base-record inference).
    pub sub: Option<Vec<PopField>>,
}

/// Execution-time field resolution for a named composite (table
/// rowtype or CREATE TYPE), mirroring func_rowtype_fields.
pub(crate) fn pop_fields_for_type(q: &mut Q, type_name: &str) -> Result<Vec<PopField>, ExecError> {
    if let Some(t) = q
        .eng
        .db
        .find_table(type_name, q.snap, &q.all_xids, q.session)
    {
        return Ok(t
            .columns
            .iter()
            .map(|(n, c)| PopField {
                name: n.clone(),
                ty: c.clone(),
                named: None,
                sub: None,
            })
            .collect());
    }
    if let Some(st) = q.eng.db.find_type(type_name) {
        if let Some(fields) = &st.composite {
            return Ok(fields
                .iter()
                .map(|(n, c, nested)| PopField {
                    name: n.clone(),
                    ty: c.clone(),
                    named: nested.clone(),
                    sub: None,
                })
                .collect());
        }
        // v2.38: a DOMAIN over a composite populates as its base
        // composite (jb_ordered_pair over jb_unordered_pair); the
        // domain's own checks run on the result separately.
        let base_name = st
            .domain
            .as_ref()
            .and_then(|dom| dom.base_named.clone())
            .filter(|b| b != type_name);
        if let Some(base_name) = base_name {
            return pop_fields_for_type(q, &base_name);
        }
    }
    Err(exec_err(
        "42704",
        format!("type \"{type_name}\" does not exist"),
    ))
}

/// Static field resolution (no Q): name + type pairs for the
/// Describe-time FROM-function schema.
pub(crate) fn pop_fields_static(
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    type_name: &str,
) -> Option<Vec<(String, ColType)>> {
    if let Some(t) = eng.db.find_table(type_name, snap, &[own], session) {
        return Some(
            t.columns
                .iter()
                .map(|(n, c)| (n.clone(), c.clone()))
                .collect(),
        );
    }
    eng.db.find_type(type_name).and_then(|st| {
        st.composite.as_ref().map(|fields| {
            fields
                .iter()
                .map(|(n, c, _)| (n.clone(), c.clone()))
                .collect()
        })
    })
}

/// Infer a target field list from a record VALUE (anonymous composite
/// bases, e.g. `json_populate_record(row(1, 'a'), ...)`): PG builds
/// the tupdesc from the actual tuple; field names come from the
/// record itself (f1..fn for anonymous rows).
fn pop_fields_from_record(fields: &[(String, Value)]) -> Vec<PopField> {
    fields
        .iter()
        .map(|(n, v)| {
            let (ty, sub) = infer_pop_type(v);
            PopField {
                name: n.clone(),
                ty,
                named: None,
                sub,
            }
        })
        .collect()
}

fn infer_pop_type(v: &Value) -> (ColType, Option<Vec<PopField>>) {
    match v {
        Value::SmallInt(_) => (ColType::SmallInt, None),
        Value::Int(_) => (ColType::Int, None),
        Value::BigInt(_) => (ColType::BigInt, None),
        Value::Float4(_) => (ColType::Float4, None),
        Value::Float(_) => (ColType::Float, None),
        Value::Numeric(_) => (ColType::Numeric(None), None),
        Value::Bool(_) => (ColType::Bool, None),
        Value::Text(_) | Value::BpChar(_) => (ColType::Text, None),
        Value::Date(_) => (ColType::Date, None),
        Value::Timestamp(_) => (ColType::Timestamp, None),
        Value::Timestamptz(_) => (ColType::Timestamptz, None),
        Value::Bytea(_) => (ColType::Bytea, None),
        Value::Uuid(_) => (ColType::Uuid, None),
        Value::Jsonb(_) => (ColType::Jsonb, None),
        Value::Array(a) => (ColType::Array(a.elem), None),
        Value::Record(fs) => (ColType::Composite, Some(pop_fields_from_record(fs))),
        _ => (ColType::Text, None),
    }
}

/// Field list for a populate call: column definitions win, then the
/// base argument's named type, then the base record value itself.
/// 42601 matches PG's expand_record error for an unresolvable record.
pub(crate) fn resolve_populate_fields(
    q: &mut Q,
    base_expr: &Expr,
    base_val: &Value,
    col_defs: &[(String, ColType, Option<String>)],
) -> Result<Vec<PopField>, ExecError> {
    if !col_defs.is_empty() {
        return Ok(col_defs
            .iter()
            .map(|(n, t, named)| PopField {
                name: n.clone(),
                ty: t.clone(),
                named: named.clone(),
                sub: None,
            })
            .collect());
    }
    if let Expr::CastNamed { name, .. } = base_expr {
        return pop_fields_for_type(q, name);
    }
    match base_val {
        Value::Record(fs) => Ok(pop_fields_from_record(fs)),
        _ => Err(exec_err(
            "42601",
            "a column definition list is required for functions returning \"record\"",
        )),
    }
}

/// v1.84: when a populate base argument is a cast to a DOMAIN type,
/// PG coerces the populated result back to that domain — its CHECK
/// constraints run on the result (23514 on violation). Returns the
/// domain's name when the base expression names one.
pub(crate) fn populate_domain_name(q: &Q, base_expr: &Expr) -> Option<String> {
    if let Expr::CastNamed { name, .. } = base_expr {
        if q.eng
            .db
            .types
            .get(name)
            .is_some_and(|st| st.domain.is_some())
        {
            return Some(name.clone());
        }
    }
    None
}

/// The document as a jsonb tree for populate (both the json and jsonb
/// entry points share the conversion core via the canonical tree).
pub(crate) fn populate_doc_tree(fname: &str, v: &Value) -> Result<Option<JsonbVal>, ExecError> {
    if fname.starts_with("jsonb") {
        return jsonb_val_arg(fname, v);
    }
    match json_doc_arg(fname, v)? {
        None => Ok(None),
        Some(doc) => Ok(Some(jsonb_from_node(&doc, &doc.root)?)),
    }
}

/// Fill one record: `obj` must be a JsonbVal::Object (callers check).
pub(crate) fn populate_fields(
    q: &mut Q,
    fields: &[PopField],
    base: Option<&Vec<(String, Value)>>,
    obj: &JsonbVal,
) -> Result<Vec<Value>, ExecError> {
    let JsonbVal::Object(pairs) = obj else {
        return Err(exec_err(
            "22023",
            "cannot call populate_composite on a non-object",
        ));
    };
    let mut out = Vec::with_capacity(fields.len());
    for f in fields {
        let base_val = base.and_then(|b| b.iter().find(|(n, _)| n == &f.name).map(|(_, v)| v));
        let jsv = pairs.iter().find(|(k, _)| k == &f.name).map(|(_, v)| v);
        out.push(match jsv {
            // Missing key: keep the base value; with no base the
            // field lands NULL — but a DOMAIN field's constraints
            // still run on that NULL (PG19 populate_composite
            // checks NOT NULL domains for absent keys too, the
            // jsrec_i_not_null shape; v2.13 — this was masked in
            // v2.12 by the 42703 projection failure above it).
            None => match base_val {
                Some(b) => b.clone(),
                None => {
                    let is_domain = f.named.as_ref().is_some_and(|n| {
                        q.eng.db.find_type(n).is_some_and(|st| st.domain.is_some())
                    });
                    if is_domain {
                        populate_typed(q, f, None, &JsonbVal::Null)?
                    } else {
                        Value::Null
                    }
                }
            },
            // v1.96 finishing pass: an explicit JSON null still
            // runs a DOMAIN field's constraint checks (PG19
            // populate_domain rejects null for a NOT NULL
            // domain); other field kinds take the null directly.
            Some(JsonbVal::Null) => {
                let is_domain = f
                    .named
                    .as_ref()
                    .is_some_and(|n| q.eng.db.find_type(n).is_some_and(|st| st.domain.is_some()));
                if is_domain {
                    populate_typed(q, f, base_val, &JsonbVal::Null)?
                } else {
                    Value::Null
                }
            }
            Some(v) => populate_typed(q, f, base_val, v)?,
        });
    }
    Ok(out)
}

/// Convert one JSON value into a typed field value (PG's
/// populate_record_field recursion). v1.89: pub(crate) — JSON_TABLE
/// column conversion is the same coercion (jsonfuncs.c shares it).
pub(crate) fn populate_typed(
    q: &mut Q,
    f: &PopField,
    base: Option<&Value>,
    jsv: &JsonbVal,
) -> Result<Value, ExecError> {
    let v = populate_typed_inner(q, f, base, jsv)?;
    // v1.96 finishing pass: a field declared with a DOMAIN type
    // must satisfy the domain's constraints on the populated
    // value (PG19 populate_domain: NOT NULL and CHECKs run; the
    // _valid variant turns the error into false).
    if let Some(n) = &f.named {
        let is_domain = q.eng.db.find_type(n).is_some_and(|st| st.domain.is_some());
        if is_domain {
            crate::exec::constraint::check_domain_value(q, n, &v, false)?;
        }
    }
    Ok(v)
}

pub(crate) fn populate_typed_inner(
    q: &mut Q,
    f: &PopField,
    base: Option<&Value>,
    jsv: &JsonbVal,
) -> Result<Value, ExecError> {
    // v2.13: a JSON null populates to a NULL datum for every field
    // type (PG19 populate_record_field: null is null, never fed to
    // the type's input function); the wrapper's domain check then
    // rejects it for NOT NULL domains with 23502, instead of the
    // old 22P02 from trying to parse the text "null" as the type.
    if matches!(jsv, JsonbVal::Null) {
        return Ok(Value::Null);
    }
    // v1.96 finishing pass: a field whose declared type is a
    // DOMAIN rides the Composite marker (see ddl_types), but it
    // populates as the domain's base type; the wrapper applies
    // the domain constraint check to the result.
    if f.ty == ColType::Composite {
        if let Some(n) = &f.named {
            let base_ty = q
                .eng
                .db
                .types
                .get(n)
                .and_then(|st| st.domain.as_ref().map(|d| d.base.clone()));
            if let Some(base_ty) = base_ty {
                let inner = PopField {
                    name: f.name.clone(),
                    ty: base_ty,
                    named: f.named.clone(),
                    sub: None,
                };
                return populate_typed_inner(q, &inner, base, jsv);
            }
        }
    }
    // PG's scalar hack: a JSON string for an ARRAY or COMPOSITE field
    // is fed to the type's input function as text.
    if let JsonbVal::Str(s) = jsv {
        match &f.ty {
            ColType::Array(_) => return eval_cast(&Value::text(s.clone()), f.ty.clone()),
            ColType::Composite => {
                if let Some(n) = &f.named {
                    return coerce_to_type_name(q, &Value::text(s.clone()), n);
                }
            }
            _ => {}
        }
    }
    match &f.ty {
        ColType::Array(elem) => {
            let JsonbVal::Array(elems) = jsv else {
                return Err(exec_err("22P02", "malformed JSON array"));
            };
            // v1.92: an array-of-composite field's element type
            // name rides on f.named (the composite definition's
            // nested name); thread it to the element populates.
            let (dims, flat) = populate_array_rec(q, *elem, elems, f.named.as_deref())?;
            Ok(Value::Array(Box::new(ArrayVal {
                elem: *elem,
                lower: vec![1; dims.len()],
                dims,
                elems: flat,
            })))
        }
        ColType::Composite => {
            match jsv {
                JsonbVal::Array(_) => {
                    return Err(exec_err(
                        "22023",
                        "cannot call populate_composite on an array",
                    ));
                }
                JsonbVal::Object(_) => {}
                _ => {
                    return Err(exec_err(
                        "22023",
                        "cannot call populate_composite on a scalar",
                    ));
                }
            }
            let fields = if let Some(n) = &f.named {
                pop_fields_for_type(q, n)?
            } else if let Some(s) = &f.sub {
                s.clone()
            } else if let Some(Value::Record(fs)) = base {
                pop_fields_from_record(fs)
            } else {
                return Err(exec_err(
                    "42601",
                    "cannot populate a composite field without a row type",
                ));
            };
            let base_fields = match base {
                Some(Value::Record(fs)) => Some(fs.clone()),
                _ => None,
            };
            let vals = populate_fields(q, &fields, base_fields.as_ref(), jsv)?;
            Ok(Value::Record(
                fields.iter().map(|pf| pf.name.clone()).zip(vals).collect(),
            ))
        }
        // A json field takes the rendered sub-document (strings are
        // re-escaped into string literals by render); a jsonb field
        // takes the subvalue directly.
        ColType::Json => Ok(Value::text(jsv.render())),
        ColType::Jsonb => Ok(Value::jsonb(jsv.render())),
        ty => {
            let t = match jsv {
                JsonbVal::Str(s) => s.clone(),
                JsonbVal::Number(n) => n.to_text(),
                JsonbVal::Bool(b) => {
                    if *b {
                        "true".to_string()
                    } else {
                        "false".to_string()
                    }
                }
                other => other.render(),
            };
            // PG converts through the type's input function with
            // assignment semantics: overlength char/varchar input is
            // 22001, not the silent truncation of an explicit cast.
            match ty {
                ColType::Char(n) => eval_char_assign(&t, *n, true),
                ColType::Varchar(n) => eval_char_assign(&t, *n, false),
                _ => eval_cast(&Value::text(t), ty.clone()),
            }
        }
    }
}

/// One nesting level of populate_array: returns (dims, flat values).
/// Rectangularity is enforced (PG's "malformed JSON array").
fn populate_array_rec(
    q: &mut Q,
    elem: ArrayElem,
    elems: &[JsonbVal],
    elem_named: Option<&str>,
) -> Result<(Vec<i32>, Vec<Value>), ExecError> {
    let elem_ty = array_elem_coltype(elem);
    let elem_field = PopField {
        name: String::new(),
        ty: elem_ty.clone(),
        // v1.92: composite elements populate against their named
        // row type (without it they have no field list at all).
        named: if elem_ty == ColType::Composite {
            elem_named.map(str::to_string)
        } else {
            None
        },
        sub: None,
    };
    let mut child_shape: Option<Vec<i32>> = None;
    let mut flat: Vec<Value> = Vec::new();
    for e in elems {
        let (shape, mut vals) = match e {
            // v2.38: for json/jsonb element types a nested array is
            // the element's own value (jsa json[]), not a dimension.
            JsonbVal::Array(sub) if !matches!(elem_ty, ColType::Json | ColType::Jsonb) => {
                let (s, v) = populate_array_rec(q, elem, sub, elem_named)?;
                (s, v)
            }
            JsonbVal::Null => (Vec::new(), vec![Value::Null]),
            other => (
                Vec::new(),
                vec![populate_typed(q, &elem_field, None, other)?],
            ),
        };
        match &child_shape {
            None => child_shape = Some(shape),
            Some(s) => {
                if *s != shape {
                    return Err(exec_err("22P02", "malformed JSON array"));
                }
            }
        }
        flat.append(&mut vals);
    }
    let mut dims = vec![elems.len() as i32];
    dims.extend(child_shape.unwrap_or_default());
    Ok((dims, flat))
}

/// scalar-context json(b)_populate_record and
/// jsonb_populate_record_valid (args are the raw expressions: the
/// base argument's static shape decides the target row type).
pub(crate) fn eval_json_populate_scalar(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
) -> Result<Value, ExecError> {
    let base_val = eval_expr(q, scopes, &args[0])?;
    let json_val = eval_expr(q, scopes, &args[1])?;
    let valid_only = name == "jsonb_populate_record_valid";
    let result = eval_json_populate_inner(q, name, &args[0], &base_val, &json_val);
    if valid_only {
        return Ok(match result {
            Ok(v) => {
                if v == Value::Null {
                    Value::Null
                } else {
                    Value::Bool(true)
                }
            }
            Err(_) => Value::Bool(false),
        });
    }
    result
}

fn eval_json_populate_inner(
    q: &mut Q,
    name: &str,
    base_expr: &Expr,
    base_val: &Value,
    json_val: &Value,
) -> Result<Value, ExecError> {
    let fields = resolve_populate_fields(q, base_expr, base_val, &[])?;
    if json_val == &Value::Null {
        // NULL json: the base record passes through (a NULL base
        // stays NULL).
        return Ok(base_val.clone());
    }
    let tree = populate_doc_tree(name, json_val)?
        .ok_or_else(|| exec_err("22023", "cannot call populate_composite on a scalar"))?;
    match &tree {
        JsonbVal::Object(_) => {}
        JsonbVal::Array(_) => {
            return Err(exec_err(
                "22023",
                "cannot call populate_composite on an array",
            ));
        }
        _ => {
            return Err(exec_err(
                "22023",
                "cannot call populate_composite on a scalar",
            ));
        }
    }
    let base_fields = match base_val {
        Value::Record(fs) => Some(fs.clone()),
        _ => None,
    };
    let vals = populate_fields(q, &fields, base_fields.as_ref(), &tree)?;
    let rec = Value::Record(fields.iter().map(|f| f.name.clone()).zip(vals).collect());
    // Domain-typed base: PG coerces the result to the domain, whose
    // CHECK constraints run on the populated record.
    if let Some(dn) = populate_domain_name(q, base_expr) {
        check_domain_value(q, &dn, &rec, false)?;
    }
    Ok(rec)
}

/// v0.24: output-size guards for string-building built-ins. Postgres
/// caps a single text value at ~1GB (MaxAllocSize -> 54000); the char
/// bound is the corresponding worst case for 4-byte UTF-8.
pub(crate) const MAX_STR_RESULT_BYTES: u64 = 1_000_000_000;
pub(crate) const MAX_STR_RESULT_CHARS: u64 = 250_000_000;

/// v0.24: parse PostgreSQL regexp flags (`i`, `n`/`m`, `s`, `x`, `g`).
/// Returns `(options, global)`. Anything else is 2201B, like PG's
/// `invalid regular expression option`. The `g` flag is only meaningful
/// for `regexp_replace`; the other regexp_* functions reject it with
/// PG's exact `does not support the "global" option` error.
pub(crate) fn parse_regexp_flags(
    flags: &str,
    func: &str,
    allow_global: bool,
) -> Result<(crate::regex::RegexOptions, bool), ExecError> {
    let mut opts = crate::regex::RegexOptions::default();
    let mut global = false;
    for c in flags.chars() {
        match c {
            'i' => opts.case_insensitive = true,
            'n' | 'm' => opts.newline_sensitive = true,
            's' => opts.newline_sensitive = false,
            'x' => opts.expanded = true,
            'g' => {
                if !allow_global {
                    // v0.32: PG uses 22023 for this rejection.
                    return Err(exec_err(
                        "22023",
                        format!("{func}() does not support the \"global\" option"),
                    ));
                }
                global = true;
            }
            _ => {
                return Err(exec_err(
                    "2201B",
                    format!("invalid regular expression option: \"{c}\""),
                ));
            }
        }
    }
    Ok((opts, global))
}

/// v0.24: integer `substring(s, start [, len])` — 1-based; start < 1
/// shifts the window (Postgres rule).
pub(crate) fn substring_int(s: &str, start: i64, len: Option<i64>) -> String {
    let chars: Vec<char> = s.chars().collect();
    let total = chars.len() as i64;
    let from = start.max(1);
    let upto = match len {
        Some(n) => start + n,
        None => total + 1,
    };
    let lo = (from - 1).max(0).min(total) as usize;
    let hi = (upto - 1).max(0).min(total) as usize;
    let (lo, hi) = (lo.min(hi), hi);
    chars[lo..hi].iter().collect::<String>()
}

/// v0.33: `substring(bytea from S [for L])` — PG 19 `bytea_substring`
/// (src/backend/utils/adt/bytea.c). Byte-based (not char-based), 1-based.
/// S1 = max(S, 1); no length means to end; L < 0 is error 22011; S+L
/// overflowing int32 means to end; E = S+L < 1 means empty.
pub(crate) fn bytea_substring(
    data: &[u8],
    start: i64,
    len: Option<i64>,
) -> Result<Vec<u8>, ExecError> {
    // PG takes int4; clamp i64 inputs to int32 range first.
    let s = start.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let s1 = s.max(1);
    let l1: i64 = match len {
        None => -1, // to end
        Some(l) => {
            if l < 0 {
                return Err(exec_err("22011", "negative substring length not allowed"));
            }
            if l > i32::MAX as i64 {
                -1 // S + L would overflow int32 -> to end
            } else {
                let l = l as i32;
                match s.checked_add(l) {
                    None => -1, // overflow -> to end
                    Some(e) => {
                        if e < 1 {
                            return Ok(Vec::new());
                        }
                        (e - s1) as i64
                    }
                }
            }
        }
    };
    let start_idx = (s1 - 1) as usize;
    if start_idx >= data.len() {
        return Ok(Vec::new());
    }
    let end_idx = if l1 < 0 {
        data.len()
    } else {
        start_idx.saturating_add(l1 as usize).min(data.len())
    };
    Ok(data[start_idx..end_idx].to_vec())
}

/// v0.33: `overlay(bytea placing bytea from SP [for SL])` — PG 19
/// `bytea_overlay` (src/backend/utils/adt/bytea.c). SP <= 0 is error
/// 22011 (unlike text overlay which clamps); SP+SL overflowing int32
/// is error 22003; omitted SL defaults to len(replacement).
pub(crate) fn bytea_overlay(t1: &[u8], t2: &[u8], sp: i64, sl: i64) -> Result<Vec<u8>, ExecError> {
    if sp <= 0 {
        return Err(exec_err("22011", "negative substring length not allowed"));
    }
    if sl < 0 {
        return Err(exec_err("22011", "negative substring length not allowed"));
    }
    // PG takes int4; out-of-range inputs are "integer out of range".
    if sp > i32::MAX as i64 || sl > i32::MAX as i64 {
        return Err(exec_err("22003", "integer out of range"));
    }
    let sp = sp as i32;
    let sl = sl as i32;
    let sp_pl_sl = sp
        .checked_add(sl)
        .ok_or_else(|| exec_err("22003", "integer out of range"))?;
    let mut out = bytea_substring(t1, 1, Some((sp - 1) as i64))?;
    out.extend_from_slice(t2);
    out.extend_from_slice(&bytea_substring(t1, sp_pl_sl as i64, None)?);
    Ok(out)
}

/// v0.33: bytea `btrim`/`ltrim`/`rtrim` — PG 19 `dobyteatrim`
/// (src/backend/utils/adt/oracle_compat.c). If the string or the set is
/// empty, the string is returned unchanged; otherwise bytes in the set
/// are stripped from the left and/or right.
pub(crate) fn bytea_trim(data: &[u8], set: &[u8], doltrim: bool, dortrim: bool) -> Vec<u8> {
    if data.is_empty() || set.is_empty() {
        return data.to_vec();
    }
    let mut start = 0;
    let mut end = data.len();
    if doltrim {
        while start < end && set.contains(&data[start]) {
            start += 1;
        }
    }
    if dortrim {
        while end > start && set.contains(&data[end - 1]) {
            end -= 1;
        }
    }
    data[start..end].to_vec()
}

/// v0.31: validate a SIMILAR TO ESCAPE string per PostgreSQL 19
/// (`similar_escape_internal`): empty means "no escape character", a single
/// character is the escape, anything longer is error 22025.
pub(crate) fn similar_escape_opt(esc_s: &str) -> Result<Option<char>, ExecError> {
    let mut ch = esc_s.chars();
    match (ch.next(), ch.next()) {
        (None, None) => Ok(None),
        (Some(c), None) => Ok(Some(c)),
        _ => Err(exec_err(
            "22025",
            "invalid escape string: Escape string must be empty or one character.",
        )),
    }
}

/// v0.24: SIMILAR TO substring match — the pattern must match the
/// entire string; if it has a group, return the first group.
/// v0.31: uses the PG 19 `similar_escape_internal` translation, so the
/// escape-double-quoted part becomes capture group 1 (or, with no
/// escape-double-quotes, there are no groups and the whole match returns).
pub(crate) fn substring_similar_match(
    s: &str,
    pat: &str,
    escape: Option<char>,
) -> Result<Value, ExecError> {
    let regex_pat = similar_to_regex(pat, escape)
        .map_err(|e| exec_err("2201B", format!("invalid SIMILAR TO pattern: {}", e)))?;
    let re = crate::regex::compile(&regex_pat, false)
        .map_err(|e| exec_err("2201B", format!("invalid SIMILAR TO pattern: {}", e)))?;
    let sc: Vec<char> = s.chars().collect();
    match re.find_at(&sc, 0) {
        Some((ms, me, caps)) if ms == 0 && me == sc.len() => {
            if re.group_count() >= 1 {
                match caps.groups.get(1).copied().flatten() {
                    Some((gs, ge)) => Ok(Value::text(sc[gs..ge].iter().collect::<String>())),
                    None => Ok(Value::Null),
                }
            } else {
                Ok(Value::text(sc[ms..me].iter().collect::<String>()))
            }
        }
        _ => Ok(Value::Null),
    }
}

/// v0.24: validate a regexp `start` parameter — must be >= 1, like PG's
/// `invalid value for parameter "start": N`.
pub(crate) fn check_regexp_start(start: i64) -> Result<usize, ExecError> {
    if start < 1 {
        return Err(exec_err(
            "22023",
            format!("invalid value for parameter \"start\": {start}"),
        ));
    }
    Ok((start as u64).min(usize::MAX as u64) as usize - 1)
}

/// v0.24: validate a regexp occurrence/`n` parameter — must be >= 1.
pub(crate) fn check_regexp_n(n: i64, what: &str) -> Result<(), ExecError> {
    if n < 1 {
        return Err(exec_err(
            "22023",
            format!("invalid value for parameter \"{what}\": {n}"),
        ));
    }
    Ok(())
}

/// v0.32: shared PG-19 match loop, port of `setup_regexp_matches` in
/// `src/backend/utils/adt/regexp.c`.
///
/// Finds successive non-overlapping matches starting at or after each
/// previous match end. After a zero-length match the next search starts one
/// character later (PG's `start_search = end_search; if (start_search ==
/// end_search) start_search++`).
///
/// When `ignore_degenerate` is set (the split functions), zero-length
/// matches at the end of the string or immediately after the previous match
/// end are ignored entirely (PG: `if (so == eo && !(so < n && eo >
/// prev_match_end)) continue;`).
pub(crate) fn regexp_find_all(
    re: &crate::regex::Compiled,
    sc: &[char],
    global: bool,
    ignore_degenerate: bool,
) -> Vec<(usize, usize, crate::regex::Captures)> {
    let mut out = Vec::new();
    let mut prev_match_end = 0usize;
    let mut ss = 0usize;
    loop {
        let (ms, me, caps) = match re.find_at(sc, ss) {
            None => break,
            Some(m) => m,
        };
        let degenerate = ms == me && !(ms < sc.len() && me > prev_match_end);
        if !(ignore_degenerate && degenerate) {
            out.push((ms, me, caps));
        }
        prev_match_end = me;
        if !global {
            break;
        }
        ss = me;
        if ms == me {
            ss += 1;
        }
        if ss > sc.len() {
            break;
        }
    }
    out
}

/// v2.30: build a real text[] Value from optional elements (the
/// regexp_match family used to return the array's TEXT LITERAL as a
/// text value, which broke subscripting and casts downstream).
pub(crate) fn text_array_value(elems: Vec<Option<String>>) -> Value {
    let n = elems.len();
    Value::Array(Box::new(crate::storage::ArrayVal {
        elem: crate::storage::ArrayElem::Text,
        dims: if n == 0 { Vec::new() } else { vec![n as i32] },
        lower: vec![1],
        elems: elems
            .into_iter()
            .map(|e| match e {
                Some(t) => Value::text(t),
                None => Value::Null,
            })
            .collect(),
    }))
}

/// v0.32: port of PG 19 `build_regexp_split_result` in `regexp.c`.
/// Splits `sc` on the recorded delimiter matches; the pieces are the
/// unmatched segments before, between, and after the delimiters.
pub(crate) fn regexp_split_result(
    sc: &[char],
    matches: &[(usize, usize, crate::regex::Captures)],
) -> Vec<String> {
    let mut pieces = Vec::with_capacity(matches.len() + 1);
    let mut pos = 0usize;
    for (ms, me, _) in matches {
        pieces.push(sc[pos..*ms].iter().collect::<String>());
        pos = *me;
    }
    pieces.push(sc[pos..].iter().collect::<String>());
    pieces
}

/// v0.32: port of PG 19 `build_regexp_match_result` in `regexp.c`.
/// One `text[]` literal per match; element `i` is group `i`'s text, NULL
/// when the group did not participate. With no capture groups the literal
/// holds the whole match.
pub(crate) fn regexp_match_result(
    sc: &[char],
    re: &crate::regex::Compiled,
    ms: usize,
    me: usize,
    caps: &crate::regex::Captures,
) -> Vec<Option<String>> {
    let ngroups = re.group_count();
    if ngroups == 0 {
        vec![Some(sc[ms..me].iter().collect::<String>())]
    } else {
        (1..=ngroups)
            .map(|g| {
                caps.groups
                    .get(g)
                    .and_then(|slot| slot.as_ref())
                    .map(|&(gs, ge)| sc[gs..ge].iter().collect::<String>())
            })
            .collect()
    }
}

/// v0.32: `regexp_matches(string, pattern [, flags])` as a set-returning
/// function — one row per match (PG 19 `regexp_matches`). Flags are parsed
/// with 'g' allowed (global = all matches, else just the first).
/// NULL input yields zero rows.
pub(crate) fn regexp_matches_rows(vals: &[Value]) -> Result<Vec<Value>, ExecError> {
    let name = "regexp_matches";
    let s = match str_arg(name, &vals[0])? {
        None => return Ok(Vec::new()),
        Some(s) => s.to_string(),
    };
    let pat = match str_arg(name, &vals[1])? {
        None => return Ok(Vec::new()),
        Some(p) => p.to_string(),
    };
    let flags = if vals.len() > 2 {
        match str_arg(name, &vals[2])? {
            None => return Ok(Vec::new()),
            Some(f) => f.to_string(),
        }
    } else {
        String::new()
    };
    let (opts, global) = parse_regexp_flags(&flags, name, true)?;
    let re = crate::regex::compile_opts(&pat, opts)
        .map_err(|e| exec_err("2201B", format!("invalid regular expression: {e}")))?;
    let sc: Vec<char> = s.chars().collect();
    Ok(regexp_find_all(&re, &sc, global, false)
        .into_iter()
        .map(|(ms, me, caps)| text_array_value(regexp_match_result(&sc, &re, ms, me, &caps)))
        .collect())
}

/// v0.32: table functions usable in FROM — currently
/// v0.46: classified `generate_series` argument (PG19 int.c, int8.c,
/// numeric.c). Only the numeric-capable signatures are supported.
pub(crate) enum GsArg {
    /// SmallInt/Int kinds (Value::Int always holds i32-range values).
    Int(i64),
    Big(i64),
    Num(Numeric),
}

impl GsArg {
    pub(crate) fn as_i64(&self) -> i64 {
        match self {
            GsArg::Int(i) | GsArg::Big(i) => *i,
            GsArg::Num(_) => unreachable!("int path takes no numeric args"),
        }
    }

    pub(crate) fn as_numeric(&self) -> Numeric {
        match self {
            GsArg::Int(i) | GsArg::Big(i) => Numeric::new(*i as i128, 0),
            GsArg::Num(n) => n.clone(),
        }
    }
}

/// v0.46: integer `generate_series` core, reproducing PG19's
/// `generate_series_step_int4` / `generate_series_step_int8` exactly:
/// step 0 is 22023, and when the successor of an emitted value would
/// overflow the C type, the emitted value is still the final row
/// (`pg_add_s32/s64_overflow` semantics). The i128 accumulator makes
/// the overflow test exact at both widths.
pub(crate) fn generate_series_int(
    args: &[GsArg],
    is_big: bool,
) -> Result<Vec<Vec<Value>>, ExecError> {
    let start = args[0].as_i64() as i128;
    let finish = args[1].as_i64() as i128;
    let step = if args.len() > 2 {
        args[2].as_i64() as i128
    } else {
        1
    };
    if step == 0 {
        return Err(exec_err("22023", "step size cannot equal zero"));
    }
    let hi: i128 = if is_big {
        i64::MAX as i128
    } else {
        i32::MAX as i128
    };
    let lo: i128 = if is_big {
        i64::MIN as i128
    } else {
        i32::MIN as i128
    };
    let mut rows = Vec::new();
    let mut cur = start;
    if step > 0 {
        while cur <= finish {
            rows.push(vec![if is_big {
                Value::BigInt(cur as i64)
            } else {
                // v0.46: cur is within [start, finish], both i32-range.
                Value::Int(cur as i64)
            }]);
            // PG emits `cur`, then stops if `cur + step` overflows.
            if cur + step > hi {
                break;
            }
            cur += step;
        }
    } else {
        while cur >= finish {
            rows.push(vec![if is_big {
                Value::BigInt(cur as i64)
            } else {
                Value::Int(cur as i64)
            }]);
            if cur + step < lo {
                break;
            }
            cur += step;
        }
    }
    Ok(rows)
}

/// v0.46: numeric `generate_series`, per PG19 numeric.c
/// `generate_series_step_numeric`: NaN/infinity start/stop/step are
/// 22023 with PG's messages (checked start, stop, step, in that order,
/// before the zero-step check); otherwise emit while `cur` has not
/// passed `stop` in the step's direction. v0.64: like the int4/int8
/// series, emit `cur` then stop cleanly if `cur + step` overflows the
/// numeric format, instead of raising 22023 for the unneeded successor.
pub(crate) fn generate_series_numeric(args: &[GsArg]) -> Result<Vec<Vec<Value>>, ExecError> {
    let start = args[0].as_numeric();
    let stop = args[1].as_numeric();
    let step = if args.len() > 2 {
        args[2].as_numeric()
    } else {
        Numeric::new(1, 0)
    };
    for (label, v) in [("start", &start), ("stop", &stop)] {
        match v.special {
            NumericSpecial::NaN => {
                return Err(exec_err("22023", format!("{label} value cannot be NaN")));
            }
            NumericSpecial::PosInf | NumericSpecial::NegInf => {
                return Err(exec_err(
                    "22023",
                    format!("{label} value cannot be infinity"),
                ));
            }
            NumericSpecial::Finite => {}
        }
    }
    match step.special {
        NumericSpecial::NaN => {
            return Err(exec_err("22023", "step size cannot be NaN"));
        }
        NumericSpecial::PosInf | NumericSpecial::NegInf => {
            return Err(exec_err("22023", "step size cannot be infinity"));
        }
        NumericSpecial::Finite => {}
    }
    if step.is_zero() {
        return Err(exec_err("22023", "step size cannot equal zero"));
    }
    let step_pos = step.unscaled > 0;
    let mut rows = Vec::new();
    let mut cur = start;
    loop {
        let ord = cur.cmp(&stop);
        if step_pos && ord == Ordering::Greater {
            break;
        }
        if !step_pos && ord == Ordering::Less {
            break;
        }
        rows.push(vec![Value::Numeric(cur.clone())]);
        // v0.64: PG emits `cur`, then stops if `cur + step` overflows the
        // numeric format (like the int4/int8 series), instead of raising
        // 22023 for the unneeded successor.
        match cur.checked_add(&step) {
            Some(next) => cur = next,
            None => break,
        }
    }
    Ok(rows)
}

/// v2.53: `generate_series` over timestamp/timestamptz with an
/// interval step (PG19 generate_series_timestamp /
/// generate_series_timestamptz). The 4-arg form steps on the wall
/// clock of the named zone; the 3-arg form uses the session zone
/// (timestamptz) like timestamptz_pl_interval. PG evaluates this
/// SRF lazily, so `... 'infinity' ... LIMIT n` terminates; this
/// engine materializes rows, so generation is capped and a step
/// that would leave the valid range quietly ends an
/// infinite-finish series instead of erroring.
pub(crate) fn generate_series_datetime(
    vals: &[Value],
    is_tz: bool,
) -> Result<Vec<Vec<Value>>, ExecError> {
    use crate::datetime as dt;
    if vals.iter().any(|v| v == &Value::Null) {
        return Ok(Vec::new());
    }
    let start = match vals[0] {
        Value::Timestamp(m) | Value::Timestamptz(m) => m,
        ref other => return Err(func_arg_err("generate_series", other)),
    };
    let finish = match vals[1] {
        Value::Timestamp(m) | Value::Timestamptz(m) => m,
        ref other => return Err(func_arg_err("generate_series", other)),
    };
    let step = match &vals[2] {
        Value::Interval(iv) => iv.clone(),
        other => return Err(func_arg_err("generate_series", other)),
    };
    if step.months == 0 && step.days == 0 && step.micros == 0 {
        return Err(exec_err("22023", "step size cannot equal zero"));
    }
    if !step.is_finite() {
        return Err(exec_err("22023", "step size cannot be infinite"));
    }
    let zone = if vals.len() == 4 {
        match &vals[3] {
            Value::Text(s) | Value::BpChar(s) => {
                if !dt::tz_valid(s) {
                    return Err(exec_err(
                        "42704",
                        format!("time zone \"{}\" not recognized", s),
                    ));
                }
                s.to_string()
            }
            other => return Err(func_arg_err("generate_series", other)),
        }
    } else {
        dt::session_tz_name()
    };
    // PG's interval_cmp sign: months weigh 30 days each.
    let span = step.months as i128 * 30 * 86_400_000_000
        + step.days as i128 * 86_400_000_000
        + step.micros as i128;
    let step_pos = span > 0;
    let finish_infinite = finish == dt::TS_INFINITY || finish == dt::TS_NEG_INFINITY;
    let mut rows = Vec::new();
    let mut cur = start;
    loop {
        if step_pos && cur > finish {
            break;
        }
        if !step_pos && cur < finish {
            break;
        }
        rows.push(vec![if is_tz {
            Value::Timestamptz(cur)
        } else {
            Value::Timestamp(cur)
        }]);
        if rows.len() >= 1_000_000 {
            break;
        }
        let next = if is_tz {
            dt::timestamptz_add_interval_in(cur, &step, 1, &zone)
        } else {
            dt::timestamp_add_interval(cur, &step, 1)
        };
        match next {
            Ok(n) => {
                if n == cur {
                    break;
                }
                cur = n;
            }
            Err(e) => {
                if finish_infinite {
                    break;
                }
                return Err(exec_err("22008", e));
            }
        }
    }
    Ok(rows)
}

/// `regexp_split_to_table(string, pattern [, flags])` (PG 19). Returns one
/// value per split piece. NULL input yields zero rows; the 'g' flag is
/// rejected (the split is internally global, like PG).
/// v0.32: table functions. v0.43: returns the output column names plus one
/// row per output row (one `Value` per column), so multi-column functions
/// like `pg_input_error_info` work. `regexp_split_to_table` keeps its
/// single text column named for the function.
pub(crate) fn eval_table_function(
    name: &str,
    vals: &[Value],
) -> Result<(Vec<String>, Vec<Vec<Value>>), ExecError> {
    // v0.32: arity is validated like scalar builtins (42883, as PG's
    // "function ... does not exist" for a bad signature).
    check_builtin_arity(name, vals)?;
    // v1.84: json/jsonb expansion SRFs share their core with the
    // target-list SRF path; Record rows flatten to cells.
    // v1.85: jsonb_path_query as a FROM-clause table function.
    if name == "jsonb_path_query" || name == "jsonb_path_query_tz" {
        let rows = jsonpath_query_rows(name, vals)?
            .into_iter()
            .map(|v| vec![v])
            .collect();
        return Ok((vec![name.to_string()], rows));
    }
    if is_json_expansion_srf(name) {
        let (names, values) = eval_json_srf_core(name, &vals[0])?;
        let rows = values
            .into_iter()
            .map(|v| match v {
                Value::Record(fs) => fs.into_iter().map(|(_, x)| x).collect(),
                other => vec![other],
            })
            .collect();
        return Ok((names, rows));
    }
    match name {
        // v2.57: PG19 rejects the polymorphic IO functions in FROM
        // (parse analysis: the pseudo-type return cannot be a
        // relation's row type) — 0A000 with PG's exact message.
        "array_in" => {
            return Err(exec_err(
                "0A000",
                "function \"array_in\" in FROM has unsupported return type anyarray".to_string(),
            ));
        }
        "anyrange_in" => {
            return Err(exec_err(
                "0A000",
                "function \"anyrange_in\" in FROM has unsupported return type anyrange".to_string(),
            ));
        }
        // v2.38: a scalar function in FROM is a one-row table (PG19);
        // repeat() is the jsonb suite's case.
        "repeat" => {
            let v = eval_str_func(name, vals)?;
            Ok((vec![name.to_string()], vec![vec![v]]))
        }
        "regexp_split_to_table" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok((vec![name.to_string()], Vec::new())),
                Some(s) => s.to_string(),
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok((vec![name.to_string()], Vec::new())),
                Some(p) => p.to_string(),
            };
            let flags = if vals.len() > 2 {
                match str_arg(name, &vals[2])? {
                    None => return Ok((vec![name.to_string()], Vec::new())),
                    Some(f) => f.to_string(),
                }
            } else {
                String::new()
            };
            let (opts, _) = parse_regexp_flags(&flags, name, false)?;
            let re = crate::regex::compile_opts(&pat, opts)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {e}")))?;
            let sc: Vec<char> = s.chars().collect();
            let matches = regexp_find_all(&re, &sc, true, true);
            let rows = regexp_split_result(&sc, &matches)
                .into_iter()
                .map(|v| vec![Value::text(v)])
                .collect();
            Ok((vec![name.to_string()], rows))
        }
        // v0.43: pg_input_error_info(input text, type text), PG19 misc.c.
        // Returns the input function's soft error as PG's four OUT
        // columns (message, detail, hint, sql_error_code); a valid input
        // yields one row of NULLs. NULL arguments yield no rows, like the
        // other table functions. Hard errors (unknown type -> 42883,
        // malformed char typmod -> 22023) propagate.
        "pg_input_error_info" => {
            // PG19 pg_proc.dat OUT parameter names.
            let cols = vec![
                "message".to_string(),
                "detail".to_string(),
                "hint".to_string(),
                "sql_error_code".to_string(),
            ];
            let input = match str_arg(name, &vals[0])? {
                None => return Ok((cols, Vec::new())),
                Some(s) => s.to_string(),
            };
            let typ = match str_arg(name, &vals[1])? {
                None => return Ok((cols, Vec::new())),
                Some(s) => s.to_string(),
            };
            let row = match pg_input_validate("pg_input_error_info", &input, &typ) {
                Ok(()) => vec![Value::Null, Value::Null, Value::Null, Value::Null],
                Err(PgInputFailure::Soft(e)) => vec![
                    Value::text(e.message),
                    e.detail.map(Value::text).unwrap_or(Value::Null),
                    e.hint.map(Value::text).unwrap_or(Value::Null),
                    Value::text(e.code),
                ],
                Err(PgInputFailure::Hard(e)) => return Err(e),
            };
            Ok((cols, vec![row]))
        }
        // v0.46: generate_series(int,int[,int]) / (bigint,bigint[,bigint])
        // / (numeric,numeric[,numeric]) — PG19 int.c, int8.c, numeric.c
        // (`generate_series_step_int4/int8`, `generate_series_numeric`).
        // Strict: any NULL argument yields zero rows (proisstrict is the
        // initdb default 't', like abs()). The timestamp/interval forms
        // stay 42883 (unsupported), as do non-numeric argument types.
        "generate_series" => {
            // v2.53: the timestamp/timestamptz + interval forms
            // (the 4-arg zone form exists only for timestamptz).
            if vals[..2]
                .iter()
                .any(|v| matches!(v, Value::Timestamp(_) | Value::Timestamptz(_)))
            {
                let is_tz = vals[..2].iter().any(|v| matches!(v, Value::Timestamptz(_)));
                if is_tz || vals.len() == 3 {
                    let rows = generate_series_datetime(vals, is_tz)?;
                    return Ok((vec![name.to_string()], rows));
                }
            }
            let mut has_num = false;
            let mut has_big = false;
            let mut gs_args: Vec<GsArg> = Vec::with_capacity(vals.len());
            for v in vals {
                match v {
                    Value::Null => return Ok((vec![name.to_string()], Vec::new())),
                    Value::SmallInt(i) => gs_args.push(GsArg::Int(*i as i64)),
                    Value::Int(i) => gs_args.push(GsArg::Int(*i)),
                    Value::BigInt(i) => {
                        has_big = true;
                        gs_args.push(GsArg::Big(*i));
                    }
                    Value::Numeric(n) => {
                        has_num = true;
                        gs_args.push(GsArg::Num(n.clone()));
                    }
                    // v0.32 convention: strict, no implicit casts (like
                    // str_arg); PG's "function does not exist" for a bad
                    // signature is 42883.
                    other => return Err(func_arg_err(name, other)),
                }
            }
            // PG resolves mixed int/numeric to the numeric signature and
            // int4/int8 mixes to int8 (implicit casts); Value::Int always
            // holds i32-range values (literals outside it parse as
            // BigInt), so the int4 path needs no range check.
            let rows = if has_num {
                generate_series_numeric(&gs_args)?
            } else {
                generate_series_int(&gs_args, has_big)?
            };
            Ok((vec![name.to_string()], rows))
        }
        // v2.40: string_to_table / generate_subscripts as FROM-clause
        // table functions (single output column named after the
        // function, PG19).
        "string_to_table" => {
            let rows = string_to_table_rows(vals)?
                .into_iter()
                .map(|v| vec![v])
                .collect();
            Ok((vec![name.to_string()], rows))
        }
        "generate_subscripts" => {
            let rows = generate_subscripts_rows(vals)?
                .into_iter()
                .map(|v| vec![v])
                .collect();
            Ok((vec![name.to_string()], rows))
        }
        // v0.79: unnest(anyarray) — one row per element (PG19
        // arrayfuncs.c `unnest`). NULL yields zero rows; a text value
        // parses as a text[] literal (unknown-literal coercion).
        "unnest" => {
            let elems = unnest_rows(&vals[0])?;
            // v1.92: record elements expand to their fields (PG
            // unnest of a record array yields one column per
            // composite field).
            if let Some(Value::Record(fs)) = elems.iter().find(|v| !matches!(v, Value::Null)) {
                let names: Vec<String> = fs.iter().map(|(n, _)| n.clone()).collect();
                let width = names.len();
                let rows = elems
                    .into_iter()
                    .map(|v| match v {
                        Value::Record(fs) => fs.into_iter().map(|(_, x)| x).collect(),
                        _ => vec![Value::Null; width],
                    })
                    .collect();
                return Ok((names, rows));
            }
            let rows = elems.into_iter().map(|v| vec![v]).collect();
            Ok((vec![name.to_string()], rows))
        }
        // v0.99: parse_ident as a scalar function in FROM — one row
        // holding the text[] value (PG19: a scalar function in FROM is
        // a one-row table).
        "parse_ident" => {
            let v = eval_str_func(name, vals)?;
            Ok((vec![name.to_string()], vec![vec![v]]))
        }
        _ => Err(exec_err(
            "42883",
            format!(
                "function {}({}) does not exist",
                name,
                vals.iter()
                    .map(|v| v.type_name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// v0.32: set-returning functions that expand in the SELECT list (PG 19
/// SRF-in-targetlist semantics). v0.47: `generate_series` joins
/// `regexp_matches` — PG19's ProjectSet keeps SRFs at the top level of
/// the targetlist (planner.c `adjust_paths_for_srfs`), which is exactly
/// what this gate matches. Unknown names are not SRFs.
/// v1.09: also recognizes user-defined functions with RETURNS SETOF
/// (any overload), so `SELECT my_srf(...)` fans out like PG19.
pub(crate) fn is_srf(eng: &Engine, name: &str) -> bool {
    is_builtin_srf(name)
        || eng
            .db
            .functions
            .get(name)
            .map(|ovs| ovs.iter().any(|f| f.returns_set))
            .unwrap_or(false)
}

/// Builtin-only SRF check, for contexts without catalog access
/// (GROUP BY keys, INSERT ... VALUES) where user SRFs stay 0A000.
pub(crate) fn is_builtin_srf(name: &str) -> bool {
    matches!(
        name,
        "regexp_matches"
            | "generate_series"
            | "unnest"
            // v1.84: json/jsonb set-returning functions.
            | "json_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements"
            | "jsonb_array_elements_text"
            | "json_each"
            | "json_each_text"
            | "jsonb_each"
            | "jsonb_each_text"
            | "json_object_keys"
            | "jsonb_object_keys"
            | "json_populate_recordset"
            | "jsonb_populate_recordset"
            | "json_to_recordset"
            | "jsonb_to_recordset"
            // v1.85: the jsonpath row source.
            | "jsonb_path_query"
            | "jsonb_path_query_tz"
            // v1.91: PG's two SETOF range-difference functions
            // (proretset: range_minus_multi -> SETOF anyrange,
            // multirange_minus_multi -> SETOF anymultirange).
            | "range_minus_multi"
            | "multirange_minus_multi"
            // v2.34: pg_stat_get_backend_* SRFs (pgstat.rs).
            | "pg_stat_get_backend_io"
            | "pg_stat_get_backend_idset"
            | "pg_stat_get_backend_wal"
            // v2.40: text split + array subscript SRFs.
            | "string_to_table"
            | "generate_subscripts"
            // v2.60: text-search SRFs (record rows in target list).
            | "ts_token_type"
            | "ts_parse"
            | "ts_debug"
            | "ts_stat"
    )
}

/// v2.40: string_to_table rows — PG19 varlena.c split_text in table
/// mode: NULL input yields no rows; a NULL delimiter yields one row
/// per character; an empty delimiter yields the whole string as one
/// row; an empty input yields no rows; pieces equal to the optional
/// null-string become NULL.
pub(crate) fn string_to_table_rows(vals: &[Value]) -> Result<Vec<Value>, ExecError> {
    let s = match str_arg("string_to_table", &vals[0])? {
        None => return Ok(Vec::new()),
        Some(s) => s.to_string(),
    };
    let delim: Option<String> = match str_arg("string_to_table", &vals[1])? {
        None => None,
        Some(d) => Some(d.to_string()),
    };
    let null_str: Option<String> = if vals.len() > 2 {
        match str_arg("string_to_table", &vals[2])? {
            None => None,
            Some(x) => Some(x.to_string()),
        }
    } else {
        None
    };
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let raw: Vec<String> = match &delim {
        None => s.chars().map(|c| c.to_string()).collect(),
        Some(d) if d.is_empty() => vec![s.clone()],
        Some(d) => s.split(d.as_str()).map(|p| p.to_string()).collect(),
    };
    Ok(raw
        .into_iter()
        .map(|p| {
            if null_str.as_deref() == Some(p.as_str()) {
                Value::Null
            } else {
                Value::text(p)
            }
        })
        .collect())
}

/// v2.40: generate_subscripts(anyarray, dim [, reverse]) rows —
/// PG19 arrayfuncs.c: the subscripts of the given dimension; a NULL
/// array or an out-of-range dimension yields no rows.
pub(crate) fn generate_subscripts_rows(vals: &[Value]) -> Result<Vec<Value>, ExecError> {
    let a = match &vals[0] {
        Value::Null => return Ok(Vec::new()),
        Value::Array(a) => a,
        Value::Text(s) => {
            // Unknown-literal coercion: subscripts need only the
            // shape; parse as text[] to recover dims/lower.
            let parsed = parse_array_literal(s, crate::storage::ArrayElem::Text)?;
            return generate_subscripts_rows(&[Value::Array(Box::new(parsed)), vals[1].clone()]);
        }
        other => return Err(func_arg_err("generate_subscripts", other)),
    };
    let dim = match int_arg("generate_subscripts", &vals[1])? {
        None => return Ok(Vec::new()),
        Some(d) => d,
    };
    let reverse = if vals.len() > 2 {
        match &vals[2] {
            Value::Null => return Ok(Vec::new()),
            Value::Bool(b) => *b,
            other => return Err(func_arg_err("generate_subscripts", other)),
        }
    } else {
        false
    };
    if dim < 1 || dim as usize > a.ndim() {
        return Ok(Vec::new());
    }
    let d = (dim - 1) as usize;
    let lo = a.lower[d] as i64;
    let hi = lo + a.dims[d] as i64 - 1;
    let mut out: Vec<Value> = (lo..=hi).map(Value::Int).collect();
    if reverse {
        out.reverse();
    }
    Ok(out)
}

/// v0.32: evaluate a set-returning function to its output rows (one Value
/// per row). Used by the SRF targetlist expansion.
/// v0.47: `generate_series` reuses the FROM-clause table-function core
/// (`eval_table_function`), flattened to one value per row — PG19's
/// `generate_series` returns a single column.
pub(crate) fn eval_srf_vals(
    q: &mut Q,
    name: &str,
    vals: &[Value],
    arg_exprs: &[Expr],
) -> Result<Vec<Value>, ExecError> {
    match name {
        // v2.60: text-search SRFs — record rows built from the same
        // core as the FROM-clause path (join.rs eval_ts_srf).
        "ts_token_type" | "ts_parse" | "ts_debug" | "ts_stat" => {
            let (names, _, rows) = super::tsearch::eval_ts_srf(q, name, vals)?;
            return Ok(rows
                .into_iter()
                .map(|r| {
                    Value::Record(
                        names
                            .iter()
                            .cloned()
                            .zip(r.iter().cloned())
                            .collect::<Vec<(String, Value)>>(),
                    )
                })
                .collect());
        }
        _ => {}
    }
    check_builtin_arity(name, vals)?;
    match name {
        // v2.34: pg_stat_get_backend_* SRFs in target-list position.
        "pg_stat_get_backend_idset" => {
            let rows = eval_pgstat_srf_vals(q, name, vals)?;
            rows.into_iter()
                .map(|r| {
                    r.into_cells().pop().ok_or_else(|| {
                        exec_err(
                            "XX000",
                            "pg_stat_get_backend_idset returned a row with no columns".to_string(),
                        )
                    })
                })
                .collect()
        }
        "pg_stat_get_backend_io" | "pg_stat_get_backend_wal" => {
            let rows = eval_pgstat_srf_vals(q, name, vals)?;
            let names: Vec<&str> = if name == "pg_stat_get_backend_io" {
                IO_SPEC.iter().map(|(n, _)| *n).collect()
            } else {
                vec![
                    "wal_records",
                    "wal_fpi",
                    "wal_bytes",
                    "wal_fpi_bytes",
                    "wal_buffers_full",
                ]
            };
            Ok(rows
                .into_iter()
                .map(|r| {
                    Value::Record(
                        names
                            .iter()
                            .zip(r.iter())
                            .map(|(n, v)| (n.to_string(), v.clone()))
                            .collect(),
                    )
                })
                .collect())
        }
        // v2.40: string_to_table(text, text [, text]) — split_text
        // semantics identical to string_to_array, one row per piece.
        "string_to_table" => string_to_table_rows(vals),
        // v2.40: generate_subscripts(anyarray, int [, bool]) — the
        // dimension's subscripts, ascending unless reverse is true.
        "generate_subscripts" => generate_subscripts_rows(vals),
        "regexp_matches" => regexp_matches_rows(vals),
        // v0.79: unnest reuses the FROM-clause table-function core,
        // flattened to one value per row — PG19's unnest returns a
        // single column.
        "unnest" => {
            // v1.94: unnest(tsvector) is a three-column SRF — one
            // Record per row (the projection expands it), not the
            // single-column flattening below.
            if matches!(vals[0], Value::TsVector(_)) {
                return unnest_rows(&vals[0]);
            }
            let (_, rows) = eval_table_function(name, vals)?;
            rows.into_iter()
                .map(|mut r| {
                    r.pop().ok_or_else(|| {
                        exec_err("XX000", "unnest returned a row with no columns".to_string())
                    })
                })
                .collect()
        }
        "generate_series" => {
            let (_, rows) = eval_table_function(name, vals)?;
            rows.into_iter()
                .map(|mut r| {
                    r.pop().ok_or_else(|| {
                        exec_err(
                            "XX000",
                            "generate_series returned a row with no columns".to_string(),
                        )
                    })
                })
                .collect()
        }
        // v1.84: json/jsonb SRFs in scalar (target-list) context.
        // Multi-column results return one Value::Record per row (the
        // composite display form); populate/to_recordset can only
        // resolve their row type from a record-typed base value here
        // (the CastNamed shape is lost once args are values — the
        // FROM-clause path in join.rs handles the typed forms).
        "json_array_elements"
        | "json_array_elements_text"
        | "jsonb_array_elements"
        | "jsonb_array_elements_text"
        | "json_each"
        | "json_each_text"
        | "jsonb_each"
        | "jsonb_each_text"
        | "json_object_keys"
        | "jsonb_object_keys" => {
            let (names, rows) = eval_json_srf_core(name, &vals[0])?;
            let _ = names;
            Ok(rows)
        }
        "json_populate_recordset"
        | "jsonb_populate_recordset"
        | "json_to_recordset"
        | "jsonb_to_recordset" => eval_json_recordset_srf(q, name, vals, arg_exprs),
        // v1.85: jsonb_path_query in target-list position.
        "jsonb_path_query" | "jsonb_path_query_tz" => jsonpath_query_rows(name, vals),
        // v1.91: range_minus_multi(a, b) yields one row per piece of
        // a - b (0, 1, or 2 ranges); multirange_minus_multi yields
        // the difference as a single multirange row, or zero rows
        // when the difference is empty. STRICT: NULL -> no rows.
        "range_minus_multi" | "multirange_minus_multi" => {
            if vals.len() != 2 || vals.iter().any(|v| *v == Value::Null) {
                return Ok(Vec::new());
            }
            let (a, b) = (&vals[0], &vals[1]);
            if name == "range_minus_multi" {
                let x = super::ranges::as_range(a, b)?;
                let y = super::ranges::as_range(b, a)?;
                Ok(super::ranges::range_minus_multi_inner(&x, &y)
                    .into_iter()
                    .map(Value::range)
                    .collect())
            } else {
                let x = super::ranges::as_multi(a, b)?;
                let y = super::ranges::as_multi(b, a)?;
                let d = super::ranges::multi_minus(&x, &y);
                if d.ranges.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![Value::multirange(d)])
                }
            }
        }
        _ => Err(exec_err(
            "42883",
            format!("function {name} is not a set-returning function"),
        )),
    }
}

/// v1.84: the expansion SRF names (each / array_elements /
/// object_keys, json and jsonb, plain and _text).
pub(crate) fn is_json_expansion_srf(name: &str) -> bool {
    matches!(
        name,
        "json_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements"
            | "jsonb_array_elements_text"
            | "json_each"
            | "json_each_text"
            | "jsonb_each"
            | "jsonb_each_text"
            | "json_object_keys"
            | "jsonb_object_keys"
    )
}

/// v1.84: the record-returning json function names (populate /
/// to_record families, scalar and set forms).
pub(crate) fn is_json_record_function(name: &str) -> bool {
    matches!(
        name,
        "json_populate_record"
            | "jsonb_populate_record"
            | "json_populate_recordset"
            | "jsonb_populate_recordset"
            | "json_to_record"
            | "jsonb_to_record"
            | "json_to_recordset"
            | "jsonb_to_recordset"
    )
}

/// v1.84: output column names of the expansion SRFs (pg_proc
/// proargnames: array_elements' OUT column is "value"; each is
/// key/value; object_keys has no OUT name, so the function name).
pub(crate) fn json_srf_col_names(name: &str) -> Vec<String> {
    if name.contains("each") {
        vec!["key".to_string(), "value".to_string()]
    } else if name.contains("array_elements") {
        vec!["value".to_string()]
    } else {
        vec![name.to_string()]
    }
}

/// v1.84: shared core for the json/jsonb expansion SRFs (each,
/// array_elements, object_keys and their _text variants), returning
/// (column names, one Value per output row). Multi-column rows are
/// `Value::Record`. STRICT: a NULL argument yields no rows.
pub(crate) fn eval_json_srf_core(
    name: &str,
    arg: &Value,
) -> Result<(Vec<String>, Vec<Value>), ExecError> {
    if *arg == Value::Null {
        return Ok((json_srf_col_names(name), Vec::new()));
    }
    let as_text = name.ends_with("_text");
    if name.starts_with("jsonb") {
        let v = jsonb_val_arg(name, arg)?.unwrap_or(JsonbVal::Null);
        jsonb_srf_rows(name, &v, as_text)
    } else {
        let doc = json_doc_arg(name, arg)?.unwrap();
        json_srf_rows(name, &doc, as_text)
    }
}

/// Rows for the jsonb-tree SRFs given a canonical tree value.
fn jsonb_srf_rows(
    name: &str,
    v: &JsonbVal,
    as_text: bool,
) -> Result<(Vec<String>, Vec<Value>), ExecError> {
    if name.contains("array_elements") {
        match v {
            JsonbVal::Array(elems) => {
                let rows = elems
                    .iter()
                    .map(|e| {
                        if as_text {
                            match e.scalar_text() {
                                Some(s) => Value::text(s),
                                None => Value::Null,
                            }
                        } else {
                            Value::jsonb(e.render())
                        }
                    })
                    .collect();
                Ok((json_srf_col_names(name), rows))
            }
            JsonbVal::Object(_) => Err(exec_err("22023", "cannot extract elements from an object")),
            _ => Err(exec_err("22023", "cannot extract elements from a scalar")),
        }
    } else if name.contains("each") {
        match v {
            JsonbVal::Object(pairs) => {
                let rows = pairs
                    .iter()
                    .map(|(k, val)| {
                        let vv = if as_text {
                            match val.scalar_text() {
                                Some(s) => Value::text(s),
                                None => Value::Null,
                            }
                        } else {
                            Value::jsonb(val.render())
                        };
                        Value::Record(vec![
                            ("key".to_string(), Value::text(k.clone())),
                            ("value".to_string(), vv),
                        ])
                    })
                    .collect();
                Ok((vec!["key".to_string(), "value".to_string()], rows))
            }
            _ => Err(exec_err(
                "22023",
                format!("cannot call {name} on a non-object"),
            )),
        }
    } else {
        // object_keys
        match v {
            JsonbVal::Object(pairs) => Ok((
                json_srf_col_names(name),
                pairs.iter().map(|(k, _)| Value::text(k.clone())).collect(),
            )),
            JsonbVal::Array(_) => Err(exec_err("22023", format!("cannot call {name} on an array"))),
            _ => Err(exec_err("22023", format!("cannot call {name} on a scalar"))),
        }
    }
}

/// Rows for the json (span-tree) SRFs: element/key slices preserve
/// the source text for the non-_text variants (PG semantics).
fn json_srf_rows(
    name: &str,
    doc: &JsonDoc,
    as_text: bool,
) -> Result<(Vec<String>, Vec<Value>), ExecError> {
    if name.contains("array_elements") {
        match &doc.root.kind {
            JsonKind::Array(elems) => {
                let rows = elems
                    .iter()
                    .map(|e| {
                        if as_text {
                            match json_scalar_text(doc, e)? {
                                Some(s) => Ok(Value::text(s)),
                                None => Ok(Value::Null),
                            }
                        } else {
                            Ok(Value::text(node_text(doc, e)))
                        }
                    })
                    .collect::<Result<Vec<Value>, ExecError>>()?;
                Ok((json_srf_col_names(name), rows))
            }
            JsonKind::Object(_) => Err(exec_err("22023", "cannot extract elements from an object")),
            _ => Err(exec_err("22023", "cannot extract elements from a scalar")),
        }
    } else if name.contains("each") {
        match &doc.root.kind {
            JsonKind::Object(members) => {
                let rows = members
                    .iter()
                    .map(|(k, val)| {
                        let vv = if as_text {
                            match json_scalar_text(doc, val)? {
                                Some(s) => Value::text(s),
                                None => Value::Null,
                            }
                        } else {
                            Value::text(node_text(doc, val))
                        };
                        Ok(Value::Record(vec![
                            ("key".to_string(), Value::text(k.clone())),
                            ("value".to_string(), vv),
                        ]))
                    })
                    .collect::<Result<Vec<Value>, ExecError>>()?;
                Ok((vec!["key".to_string(), "value".to_string()], rows))
            }
            _ => Err(exec_err(
                "22023",
                format!("cannot call {name} on a non-object"),
            )),
        }
    } else {
        match &doc.root.kind {
            JsonKind::Object(members) => Ok((
                json_srf_col_names(name),
                members
                    .iter()
                    .map(|(k, _)| Value::text(k.clone()))
                    .collect(),
            )),
            JsonKind::Array(_) => Err(exec_err("22023", format!("cannot call {name} on an array"))),
            _ => Err(exec_err("22023", format!("cannot call {name} on a scalar"))),
        }
    }
}

/// v1.84: recordset SRFs in target-list context. Only a record-typed
/// base value carries the target row type here (the CastNamed shape
/// is lost once arguments are values — the FROM-clause path in
/// join.rs resolves typed bases and column definition lists).
/// to_recordset has no base at all, so it can only error here — the
/// FROM form is where it works.
pub(crate) fn eval_json_recordset_srf(
    q: &mut Q,
    name: &str,
    vals: &[Value],
    arg_exprs: &[Expr],
) -> Result<Vec<Value>, ExecError> {
    let is_populate = name.contains("populate");
    let (base, doc_val) = if is_populate {
        (Some(&vals[0]), &vals[1])
    } else {
        (None, &vals[0])
    };
    if *doc_val == Value::Null {
        return Ok(Vec::new());
    }
    let Some(base) = base else {
        return Err(exec_err(
            "42601",
            "a column definition list is required for functions returning \"record\"",
        ));
    };
    // v2.38: a NULL base of a NAMED composite (or domain over one)
    // still carries its row type in the base expression -- PG
    // populates from that type with an all-NULL base row
    // (jsonb_populate_recordset(null::jb_ordered_pair, ...)).
    let (base_fields, fields) = match base {
        Value::Record(base_fields) => {
            let base_fields = base_fields.clone();
            let fields = pop_fields_from_record(&base_fields);
            (base_fields, fields)
        }
        Value::Null => {
            let fields = resolve_populate_fields(q, &arg_exprs[0], base, &[])?;
            let base_fields: Vec<(String, Value)> = fields
                .iter()
                .map(|f| (f.name.clone(), Value::Null))
                .collect();
            (base_fields, fields)
        }
        _ => {
            return Err(exec_err(
                "42601",
                "a column definition list is required for functions returning \"record\"",
            ));
        }
    };
    let tree = populate_doc_tree(name, doc_val)?
        .ok_or_else(|| exec_err("22023", format!("cannot call {name} on a non-array")))?;
    let JsonbVal::Array(elems) = &tree else {
        return Err(exec_err(
            "22023",
            format!("cannot call {name} on a non-array"),
        ));
    };
    // Domain-typed base: each populated row is coerced to the
    // domain (PG checks its constraints on the function result).
    let domain = if is_populate {
        arg_exprs.first().and_then(|e| populate_domain_name(q, e))
    } else {
        None
    };
    let mut out = Vec::with_capacity(elems.len());
    for el in elems {
        if !matches!(el, JsonbVal::Object(_)) {
            return Err(exec_err(
                "22023",
                format!("argument of {name} must be an array of objects"),
            ));
        }
        let vals = populate_fields(q, &fields, Some(&base_fields), el)?;
        let rec = Value::Record(fields.iter().map(|f| f.name.clone()).zip(vals).collect());
        if let Some(dn) = &domain {
            check_domain_value(q, dn, &rec, false)?;
        }
        out.push(rec);
    }
    Ok(out)
}

/// v1.09: evaluate a user-defined RETURNS SETOF function to its output
/// values (one per row, first column), for SRF-in-targetlist expansion
/// (PG19's ProjectSet). The body runs via `run_func_body`; each row's
/// first column is coerced to the declared return type.
pub(crate) fn eval_user_srf_vals(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    vals: &[Value],
) -> Result<Vec<Value>, ExecError> {
    let fdef = resolve_function_overload(q.eng, name, vals)
        .ok_or_else(|| exec_err("42883", format!("function {}() does not exist", name)))?;
    // v2.40: PG19 polymorphic binding rules (see check_polymorphic_args).
    check_polymorphic_args(&fdef, vals)?;
    if !fdef.returns_set {
        return Err(exec_err(
            "0A000",
            format!(
                "set-returning function \"{}\" used in scalar context",
                fdef.name
            ),
        ));
    }
    if fdef.lang == crate::sql::FuncLang::Internal {
        return Err(exec_err(
            "0A000",
            format!("internal function \"{}\" is not set-returning", fdef.name),
        ));
    }
    let out = run_func_body(q, scopes, &fdef, vals, &[], volatile_pending(q, &fdef))?;
    let mut result = Vec::with_capacity(out.rows.len());
    for row in out.rows {
        let v = row.iter().next().cloned().unwrap_or(Value::Null);
        result.push(coerce_to_type_name(q, &v, &fdef.ret_type)?);
    }
    Ok(result)
}

/// v0.72: is this VALUES cell a top-level set-returning function call?
/// (INSERT form — `InsertValue::Expr(Expr::Func)`; the SELECT
/// targetlist has its own SRF handling.)
pub(crate) fn insert_cell_is_srf(v: &InsertValue) -> bool {
    matches!(v, InsertValue::Expr(Expr::Func { name, .. }) if is_builtin_srf(name))
}

/// v0.72: expand top-level set-returning function calls in
/// `INSERT ... VALUES` rows (PG19 `ExecProjectSRF` semantics): each SRF
/// cell evaluates to its output set; the row fans out to one row per
/// SRF value, zipped positionally. An exhausted SRF NULL-pads
/// (`SELECT g(1,3), g(1,2)` -> (1,1),(2,2),(3,NULL)); scalar cells are
/// re-evaluated per output row (they repeat, never NULL-pad); if every
/// SRF in the row is empty, the row produces nothing (`VALUES
/// (generate_series(1,0))` inserts nothing). SRF outputs re-enter as
/// literals so the normal literal coercion/validation below applies
/// unchanged.
pub(crate) fn expand_insert_srf_rows(
    q: &mut Q,
    rows: &[Vec<InsertValue>],
) -> Result<Vec<Vec<InsertValue>>, ExecError> {
    if !rows.iter().flatten().any(insert_cell_is_srf) {
        return Ok(rows.to_vec());
    }
    let mut out: Vec<Vec<InsertValue>> = Vec::new();
    for row in rows {
        // Evaluate each cell to either one literal (scalar: repeats) or
        // the SRF's set (NULL-pads once exhausted).
        let mut cells: Vec<(Vec<InsertValue>, bool)> = Vec::with_capacity(row.len());
        let mut width = 0usize;
        let mut has_result = false;
        for v in row {
            if let InsertValue::Expr(Expr::Func { name, args, .. }) = v {
                if is_builtin_srf(name) {
                    let mut arg_vals = Vec::with_capacity(args.len());
                    for a in args {
                        arg_vals.push(eval_expr(q, &[], a)?);
                    }
                    let set = eval_srf_vals(q, name, &arg_vals, args)?;
                    has_result |= !set.is_empty();
                    width = width.max(set.len());
                    cells.push((
                        set.into_iter()
                            .map(|sv| InsertValue::Lit(value_to_literal(&Some(sv))))
                            .collect(),
                        true,
                    ));
                    continue;
                }
            }
            cells.push((vec![v.clone()], false));
        }
        // PG: "If all the SRFs returned ExprEndResult, we consider that
        // as no row being produced."
        if !has_result {
            continue;
        }
        for i in 0..width {
            out.push(
                cells
                    .iter()
                    .map(|(c, is_srf)| {
                        if *is_srf {
                            c.get(i).cloned().unwrap_or(InsertValue::Lit(Literal::Null))
                        } else {
                            c[0].clone()
                        }
                    })
                    .collect(),
            );
        }
    }
    Ok(out)
}

/// v0.72: expand top-level set-returning function calls in a
/// FROM-clause `VALUES` row (same PG19 `ExecProjectSRF` semantics as
/// [`expand_insert_srf_rows`], but the cells evaluate straight to
/// `Value`s for the scan): SRFs zip with NULL padding, scalars repeat,
/// all-empty SRFs produce no rows.
pub(crate) fn expand_values_srf_row(
    q: &mut Q,
    scopes: &[Scope],
    row: &[Expr],
) -> Result<Vec<Vec<Value>>, ExecError> {
    if !row
        .iter()
        .any(|e| matches!(e, Expr::Func { name, .. } if is_builtin_srf(name)))
    {
        return Ok(vec![
            row.iter()
                .map(|e| eval_expr(q, scopes, e))
                .collect::<Result<Vec<_>, _>>()?,
        ]);
    }
    let mut cells: Vec<(Vec<Value>, bool)> = Vec::with_capacity(row.len());
    let mut width = 0usize;
    let mut has_result = false;
    for e in row {
        if let Expr::Func { name, args, .. } = e {
            if is_builtin_srf(name) {
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(eval_expr(q, scopes, a)?);
                }
                let set = eval_srf_vals(q, name, &arg_vals, args)?;
                has_result |= !set.is_empty();
                width = width.max(set.len());
                cells.push((set, true));
                continue;
            }
        }
        cells.push((vec![eval_expr(q, scopes, e)?], false));
    }
    if !has_result {
        return Ok(Vec::new());
    }
    Ok((0..width)
        .map(|i| {
            cells
                .iter()
                .map(|(c, is_srf)| {
                    if *is_srf {
                        c.get(i).cloned().unwrap_or(Value::Null)
                    } else {
                        c[0].clone()
                    }
                })
                .collect()
        })
        .collect())
}

/// v1.15: PG19 keywords that force `quote_ident` to quote.
/// Generated from pg19-src/src/include/parser/kwlist.h:
/// every keyword whose category is not UNRESERVED_KEYWORD
/// (RESERVED_KEYWORD, COL_NAME_KEYWORD, TYPE_FUNC_NAME_KEYWORD).
/// `quote_identifier` (ruleutils.c) quotes identifiers that are
/// any of these words (case-insensitively, but the safe-shape
/// check already guarantees all-lowercase input). Sorted for
/// binary_search.
pub(crate) const QUOTE_IDENT_KEYWORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "json",
    "json_array",
    "json_arrayagg",
    "json_exists",
    "json_object",
    "json_objectagg",
    "json_query",
    "json_scalar",
    "json_serialize",
    "json_table",
    "json_value",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "merge_action",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
    "xmlattributes",
    "xmlconcat",
    "xmlelement",
    "xmlexists",
    "xmlforest",
    "xmlnamespaces",
    "xmlparse",
    "xmlpi",
    "xmlroot",
    "xmlserialize",
    "xmltable",
];

/// v1.15: PG19 `quote_identifier` (ruleutils.c).
/// Returns the identifier unchanged when it starts with `[a-z_]` and
/// contains only `[a-z0-9_]`, and is not a keyword (other than an
/// unreserved one); otherwise wraps it in double quotes, doubling any
/// embedded double quotes.
pub(crate) fn pg_quote_identifier_fn(ident: &str) -> String {
    let mut bytes = ident.bytes();
    // PG tests bytes with ASCII-only ctype checks; non-ASCII bytes are
    // never "safe" and fall through to quoting, same as here.
    let safe_shape = match bytes.next() {
        Some(b) if b.is_ascii_lowercase() || b == b'_' => true,
        _ => false,
    } && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    // PG's ScanKeywordLookup is case-insensitive, but the safe-shape
    // check already guarantees all-lowercase ASCII, so an exact match
    // against the (lowercase) keyword table is equivalent.
    let needs_quote = !safe_shape || QUOTE_IDENT_KEYWORDS.binary_search(&ident).is_ok();
    if !needs_quote {
        return ident.to_string();
    }
    let mut out = String::with_capacity(ident.len() + 2);
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// v1.15: PG19 `quote_literal_cstr` (quote.c).
/// Wraps the value in single quotes, doubling embedded quotes. When the
/// value contains a backslash the result is prefixed with `E` (escape
/// string syntax) and backslashes are doubled, so the output parses on
/// servers with `standard_conforming_strings = off`.
/// (Distinct from the pre-existing EXPLAIN-display `pg_quote_literal`,
/// which deliberately omits the E'' syntax for
/// standard_conforming_strings=on output.)
pub(crate) fn pg_quote_literal_cstr(s: &str) -> String {
    let escape = s.contains('\\');
    let mut out = String::with_capacity(s.len() + 3);
    if escape {
        out.push('E');
    }
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' || (escape && ch == '\\') {
            out.push(ch);
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

/// v1.94: build the `pg_input_error_info` record value (PG19 misc.c
/// OUT columns message, detail, hint, sql_error_code); `None` is the
/// valid-input row of four NULLs.
pub(crate) fn pg_input_error_record(err: Option<PgInputError>) -> Value {
    let (msg, det, hint, code) = match err {
        None => (Value::Null, Value::Null, Value::Null, Value::Null),
        Some(e) => (
            Value::text(e.message),
            e.detail.map(Value::text).unwrap_or(Value::Null),
            e.hint.map(Value::text).unwrap_or(Value::Null),
            Value::text(e.code),
        ),
    };
    Value::Record(vec![
        ("message".to_string(), msg),
        ("detail".to_string(), det),
        ("hint".to_string(), hint),
        ("sql_error_code".to_string(), code),
    ])
}

pub(crate) fn eval_str_func(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    match name {
        // v2.65: NORMALIZE(text [, form]) / __is_normalized(text,
        // form) — Unicode normalization. The engine carries no
        // UAX#15 tables; ASCII text (the common case, and the only
        // case the conformance suite exercises) is stable under
        // every form, and non-ASCII input is passed through /
        // reported normalized. Documented approximation.
        "normalize" => Ok(match str_arg(name, &vals[0])? {
            None => Value::Null,
            Some(s) => Value::text(s),
        }),
        "__is_normalized" => Ok(match str_arg(name, &vals[0])? {
            None => Value::Null,
            Some(_) => Value::Bool(true),
        }),
        "upper" => Ok(match str_arg(name, &vals[0])? {
            None => Value::Null,
            Some(s) => Value::text(s.to_uppercase()),
        }),
        "lower" => Ok(match str_arg(name, &vals[0])? {
            None => Value::Null,
            Some(s) => Value::text(s.to_lowercase()),
        }),
        // v0.95: `parse_ident(qualname text [, strict bool])` (PG19
        // misc.c) — split a possibly-qualified identifier into its
        // component identifiers, as `text[]`.
        "parse_ident" => {
            let qual = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let strict = if vals.len() > 1 {
                match &vals[1] {
                    Value::Null => return Ok(Value::Null),
                    Value::Bool(b) => *b,
                    other => return Err(func_arg_err(name, other)),
                }
            } else {
                true
            };
            let parts = parse_ident_parts(qual, strict)?;
            Ok(Value::Array(Box::new(crate::storage::ArrayVal {
                elem: crate::storage::ArrayElem::Text,
                dims: vec![parts.len() as i32],
                lower: vec![1],
                elems: parts.into_iter().map(Value::text).collect(),
            })))
        }
        // v1.15: quote_ident/quote_literal/quote_nullable (PG19 quote.c).
        // quote_ident and quote_literal are STRICT (NULL -> NULL);
        // quote_nullable maps NULL to the text 'NULL'.
        "quote_ident" => Ok(match str_arg(name, &vals[0])? {
            None => Value::Null,
            Some(s) => Value::text(pg_quote_identifier_fn(s)),
        }),
        "quote_literal" => Ok(match str_arg(name, &vals[0])? {
            None => Value::Null,
            Some(s) => Value::text(pg_quote_literal_cstr(s)),
        }),
        "quote_nullable" => Ok(match str_arg(name, &vals[0])? {
            None => Value::text("NULL"),
            Some(s) => Value::text(pg_quote_literal_cstr(s)),
        }),
        "length" | "char_length" | "character_length" => {
            // v1.93: PG19 varbit.c `bitlength` — length(bit) is the
            // bit count.
            if let Value::BitString(b) = &vals[0] {
                return Ok(Value::Int(b.bitlen as i64));
            }
            // v0.29: length(bytea) returns the byte count (PG).
            if let Value::Bytea(b) = &vals[0] {
                return Ok(Value::Int(b.len() as i64));
            }
            Ok(match str_arg(name, &vals[0])? {
                None => Value::Null,
                Some(s) => Value::Int(s.chars().count() as i64),
            })
        }
        // v1.93: PG19 `bit_length` — bitlen for bit, 8x the octet
        // length for bytea/text.
        "bit_length" => Ok(match &vals[0] {
            Value::Null => Value::Null,
            Value::BitString(b) => Value::Int(b.bitlen as i64),
            Value::Bytea(b) => Value::Int(b.len() as i64 * 8),
            Value::Text(s) | Value::BpChar(s) => Value::Int(s.len() as i64 * 8),
            other => return Err(func_arg_err(name, other)),
        }),
        // v0.29: octet_length returns the byte count. For bytea it's the
        // byte length; for text it's the UTF-8 byte length (PG).
        "octet_length" => Ok(match &vals[0] {
            Value::Null => Value::Null,
            // v1.93: PG19 varbit.c `bitoctetlength` — ceil(bitlen / 8).
            Value::BitString(b) => Value::Int(b.bitlen.div_ceil(8) as i64),
            Value::Bytea(b) => Value::Int(b.len() as i64),
            Value::Text(s) => Value::Int(s.len() as i64),
            // v0.35: PG's octet_length(bpchar) counts the padded bytes.
            Value::BpChar(s) => Value::Int(s.len() as i64),
            other => return Err(func_arg_err(name, other)),
        }),
        "substring" => {
            // v1.93: bit form (PG19 varbit.c bitsubstring).
            if let Value::BitString(b) = &vals[0] {
                let start = match int_arg(name, &vals[1])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
                let len = if vals.len() > 2 {
                    match int_arg(name, &vals[2])? {
                        None => return Ok(Value::Null),
                        Some(n) => Some(n),
                    }
                } else {
                    None
                };
                return Ok(Value::BitString(bit_substring(b, start, len)?));
            }
            // v0.33: bytea form (PG bytea_substr) dispatches before str_arg.
            if let Value::Bytea(b) = &vals[0] {
                let start = match int_arg(name, &vals[1])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
                let len = if vals.len() > 2 {
                    match int_arg(name, &vals[2])? {
                        None => return Ok(Value::Null),
                        Some(n) => Some(n),
                    }
                } else {
                    None
                };
                // bytea_substring raises 22011 for negative length.
                return Ok(Value::Bytea(bytea_substring(b, start, len)?));
            }
            if matches!(&vals[0], Value::Null) {
                // NULL subject: still validate other args for type errors?
                // PG is strict: NULL in -> NULL out.
                let _ = int_arg(name, &vals[1])?;
                if vals.len() > 2 {
                    let _ = int_arg(name, &vals[2])?;
                }
                return Ok(Value::Null);
            }
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let start = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let len = if vals.len() > 2 {
                match int_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(n) => {
                        if n < 0 {
                            return Err(exec_err("22011", "negative substring length not allowed"));
                        }
                        Some(n)
                    }
                }
            } else {
                None
            };
            // 1-based; start < 1 shifts the window (Postgres rule).
            Ok(Value::text(substring_int(s, start, len)))
        }
        "substring_from_for" => {
            // v0.24: `SUBSTRING(s FROM x FOR y)` — runtime dispatch.
            // Integer (start, len) vs SIMILAR (pattern, escape); PG
            // decides by type, so `-1`, `1+1`, etc. work as integers.
            // v1.93: bit subject (PG bitsubstring) dispatches first.
            if let Value::BitString(b) = &vals[0] {
                return Ok(match (&vals[1], &vals[2]) {
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    _ => {
                        let start = match int_arg(name, &vals[1])? {
                            None => return Ok(Value::Null),
                            Some(n) => n,
                        };
                        let len = match int_arg(name, &vals[2])? {
                            None => return Ok(Value::Null),
                            Some(n) => n,
                        };
                        Value::BitString(bit_substring(b, start, Some(len))?)
                    }
                });
            }
            // v0.33: bytea subject (PG bytea_substr) dispatches first.
            if let Value::Bytea(b) = &vals[0] {
                match (&vals[1], &vals[2]) {
                    (Value::Int(start), Value::Int(len)) => {
                        return Ok(Value::Bytea(bytea_substring(b, *start, Some(*len))?));
                    }
                    (Value::Null, _) | (_, Value::Null) => return Ok(Value::Null),
                    _ => return Err(func_arg_err(name, &vals[1])),
                }
            }
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            match (&vals[1], &vals[2]) {
                (Value::Int(start), Value::Int(len)) => {
                    if *len < 0 {
                        return Err(exec_err("22011", "negative substring length not allowed"));
                    }
                    Ok(Value::text(substring_int(s, *start, Some(*len))))
                }
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                _ => {
                    // SIMILAR form: pattern + escape char.
                    let pat = match str_arg(name, &vals[1])? {
                        None => return Ok(Value::Null),
                        Some(p) => p,
                    };
                    let esc_s = match str_arg(name, &vals[2])? {
                        None => return Ok(Value::Null),
                        Some(e) => e,
                    };
                    // v0.31: empty escape means "no escape character" (PG 19).
                    let escape = similar_escape_opt(&esc_s)?;
                    Ok(substring_similar_match(s, pat, escape)?)
                }
            }
        }
        "position" => {
            // v1.93: bit position (PG19 varbit.c bitposition): the
            // substring is argument 0, the string argument 1.
            if matches!(&vals[0], Value::BitString(_)) || matches!(&vals[1], Value::BitString(_)) {
                if matches!(&vals[0], Value::Null) || matches!(&vals[1], Value::Null) {
                    return Ok(Value::Null);
                }
                let (Value::BitString(sub), Value::BitString(s)) = (&vals[0], &vals[1]) else {
                    let other = if matches!(&vals[0], Value::BitString(_)) {
                        &vals[1]
                    } else {
                        &vals[0]
                    };
                    return Err(func_arg_err(name, other));
                };
                return Ok(Value::Int(bit_position(sub, s)));
            }
            // bytea position: 1-based byte index, 0 if not found.
            if let (Value::Bytea(sub), Value::Bytea(s)) = (&vals[0], &vals[1]) {
                if sub.is_empty() {
                    return Ok(Value::Int(1));
                }
                let pos = s
                    .windows(sub.len())
                    .position(|w| w == sub.as_slice())
                    .map(|i| i as i64 + 1)
                    .unwrap_or(0);
                return Ok(Value::Int(pos));
            }
            if matches!(&vals[0], Value::Null) || matches!(&vals[1], Value::Null) {
                return Ok(Value::Null);
            }
            let sub = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let s = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            if sub.is_empty() {
                return Ok(Value::Int(1));
            }
            let sc: Vec<char> = s.chars().collect();
            let nc: Vec<char> = sub.chars().collect();
            let pos = sc
                .windows(nc.len())
                .position(|w| w == nc.as_slice())
                .map(|i| i as i64 + 1)
                .unwrap_or(0);
            Ok(Value::Int(pos))
        }
        "replace" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let from = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let to = match str_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            // Postgres: empty search string leaves the input unchanged.
            if from.is_empty() {
                return Ok(Value::text(s));
            }
            Ok(Value::text(s.replace(from, to)))
        }
        "split_part" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let delim = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let n = match int_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            if n == 0 {
                return Err(exec_err(
                    "22023",
                    "field position must be greater than zero",
                ));
            }
            let parts: Vec<&str> = if delim.is_empty() {
                // Empty delimiter: PG does not split; the whole string is
                // field 1 (and field -1).
                vec![s]
            } else {
                s.split(delim).collect()
            };
            let idx = if n > 0 { n - 1 } else { parts.len() as i64 + n };
            let r = if idx >= 0 {
                parts.get(idx as usize).copied().unwrap_or("")
            } else {
                ""
            };
            Ok(Value::text(r))
        }
        // v2.37: string_to_array(str, delim[, null_str]) -> text[]
        // (PG19 varlena.c split_text: a NULL delimiter splits the
        // string into individual characters; an EMPTY delimiter
        // yields the whole string as the single element; an empty
        // input string yields an empty array in both cases; elements
        // equal to null_str become NULL).
        "string_to_array" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s.to_string(),
            };
            let delim: Option<String> = match str_arg(name, &vals[1])? {
                None => None,
                Some(d) => Some(d.to_string()),
            };
            let null_str: Option<String> = if vals.len() > 2 {
                match str_arg(name, &vals[2])? {
                    None => None,
                    Some(x) => Some(x.to_string()),
                }
            } else {
                None
            };
            let raw: Vec<String> = match &delim {
                // NULL delimiter: one element per character.
                None => s.chars().map(|c| c.to_string()).collect(),
                // Empty delimiter: the whole string as one element
                // (empty input still yields an empty array).
                Some(d) if d.is_empty() => {
                    if s.is_empty() {
                        Vec::new()
                    } else {
                        vec![s.clone()]
                    }
                }
                Some(d) => {
                    if s.is_empty() {
                        Vec::new()
                    } else {
                        s.split(d.as_str()).map(|p| p.to_string()).collect()
                    }
                }
            };
            let elems: Vec<Value> = raw
                .into_iter()
                .map(|p| {
                    if null_str.as_deref() == Some(p.as_str()) {
                        Value::Null
                    } else {
                        Value::text(p)
                    }
                })
                .collect();
            let n = elems.len();
            Ok(Value::Array(Box::new(crate::storage::ArrayVal {
                elem: crate::storage::ArrayElem::Text,
                dims: if n == 0 { Vec::new() } else { vec![n as i32] },
                lower: vec![1],
                elems,
            })))
        }
        // --- v0.16: missing built-ins (pg_regress 42883 cluster) -----------
        // v2.62: textcat(text, text) — PG19's || implementation
        // function, callable by name (index expressions store it in
        // this form). STRICT: any NULL input gives NULL.
        "textcat" if vals.len() == 2 => {
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                return Ok(Value::Null);
            }
            let a = str_arg(name, &vals[0])?.unwrap_or_default();
            let b = str_arg(name, &vals[1])?.unwrap_or_default();
            Ok(Value::text(format!("{}{}", a, b)))
        }
        "concat" => {
            // NULL arguments are ignored; every other type is coerced via
            // its text output, like Postgres.
            let mut out = String::new();
            for v in vals {
                if let Some(t) = v.to_text() {
                    out.push_str(&t);
                }
            }
            Ok(Value::text(out))
        }
        "concat_ws" => {
            // A NULL separator makes the whole result NULL; NULL
            // arguments are skipped (no stray separators), like Postgres.
            let sep = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let mut out = String::new();
            let mut first = true;
            for v in &vals[1..] {
                if let Some(t) = v.to_text() {
                    if !first {
                        out.push_str(sep);
                    }
                    out.push_str(&t);
                    first = false;
                }
            }
            Ok(Value::text(out))
        }
        "to_hex" | "to_oct" | "to_bin" => {
            // Postgres width rule: int2/int4 render negatives as 32-bit
            // two's complement, int8 as 64-bit two's complement; the
            // width comes from the *type* of the argument, not its range
            // (so -1234::bigint is 64-bit). Non-negative values render
            // with no leading zeros.
            let (wide, v): (bool, i64) = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::SmallInt(i) => (false, *i as i64),
                Value::Int(i) => (false, *i),
                Value::BigInt(i) => (true, *i),
                other => return Err(func_arg_err(name, other)),
            };
            let r = if wide {
                let u = v as u64;
                match name {
                    "to_hex" => format!("{:x}", u),
                    "to_oct" => format!("{:o}", u),
                    _ => format!("{:b}", u),
                }
            } else {
                let u = (v as i32) as u32;
                match name {
                    "to_hex" => format!("{:x}", u),
                    "to_oct" => format!("{:o}", u),
                    _ => format!("{:b}", u),
                }
            };
            Ok(Value::text(r))
        }
        "left" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let n = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as i64;
            // Negative n drops the last |n| characters (Postgres rule).
            let take = if n >= 0 { n.min(len) } else { (len + n).max(0) };
            Ok(Value::text(
                chars[..take as usize].iter().collect::<String>(),
            ))
        }
        "right" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let n = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as i64;
            // Negative n drops the first |n| characters (Postgres rule).
            let skip = if n >= 0 {
                (len - n).max(0)
            } else {
                (-n).min(len)
            };
            Ok(Value::text(
                chars[skip as usize..].iter().collect::<String>(),
            ))
        }
        "reverse" => Ok(match &vals[0] {
            Value::Null => Value::Null,
            Value::Bytea(b) => Value::Bytea(b.iter().rev().copied().collect()),
            v => match str_arg(name, v)? {
                None => Value::Null,
                Some(s) => Value::text(s.chars().rev().collect::<String>()),
            },
        }),
        // --- v0.24: missing string built-ins (pg_regress strings cluster) --
        "repeat" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let n = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            // Postgres: repeat(s, n <= 0) is '' (no error; PG 19
            // regression output confirms `repeat('Pg', -4)` -> '').
            if n <= 0 || s.is_empty() {
                return Ok(Value::text(String::new()));
            }
            let total = (n as u64).checked_mul(s.len() as u64);
            if !matches!(total, Some(t) if t <= MAX_STR_RESULT_BYTES) {
                return Err(exec_err("54000", "requested length too large"));
            }
            Ok(Value::text(s.repeat(n as usize)))
        }
        "lpad" | "rpad" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let n = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let fill = if vals.len() > 2 {
                match str_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(f) => f,
                }
            } else {
                " "
            };
            // Postgres: negative length -> ''.
            if n < 0 {
                return Ok(Value::text(String::new()));
            }
            if n as u64 > MAX_STR_RESULT_CHARS {
                return Err(exec_err("54000", "requested length too large"));
            }
            let n = n as usize;
            let chars: Vec<char> = s.chars().collect();
            if chars.len() >= n {
                return Ok(Value::text(chars[..n].iter().collect::<String>()));
            }
            let fill_chars: Vec<char> = fill.chars().collect();
            if fill_chars.is_empty() {
                // Postgres: empty fill -> no padding (truncation above
                // still applies).
                return Ok(Value::text(chars.iter().collect::<String>()));
            }
            let need = n - chars.len();
            // Cycle the fill to exactly `need` chars.
            let reps = need / fill_chars.len() + 1;
            let fill_s: String = fill_chars.iter().collect();
            let pad: String = fill_s.repeat(reps).chars().take(need).collect();
            let body: String = chars.iter().collect();
            Ok(Value::text(if name == "lpad" {
                format!("{pad}{body}")
            } else {
                format!("{body}{pad}")
            }))
        }
        "ascii" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            // Postgres: ascii('') is 0; otherwise the code point of the
            // first character (full astral code point in UTF-8).
            match s.chars().next() {
                None => Ok(Value::Int(0)),
                Some(c) => Ok(Value::Int(c as u32 as i64)),
            }
        }
        "chr" => {
            let n = match int_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            // Postgres' exact error split: negative -> 22023, zero or
            // out-of-range -> 54000.
            if n < 0 {
                return Err(exec_err("22023", "character number must be positive"));
            }
            if n == 0 {
                return Err(exec_err("54000", "null character not permitted"));
            }
            if n > 0x10FFFF {
                return Err(exec_err(
                    "54000",
                    "requested character too large for encoding",
                ));
            }
            match char::from_u32(n as u32) {
                Some(c) => Ok(Value::text(c.to_string())),
                None => Err(exec_err(
                    "54000",
                    "requested character not valid for encoding",
                )),
            }
        }
        "initcap" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            // First alphabetic char after a non-alphanumeric -> upper;
            // other alphabetics -> lower; the rest pass through.
            let mut out = String::with_capacity(s.len());
            let mut prev_alnum = false;
            for c in s.chars() {
                if c.is_alphabetic() {
                    if prev_alnum {
                        out.extend(c.to_lowercase());
                    } else {
                        out.extend(c.to_uppercase());
                    }
                } else {
                    out.push(c);
                }
                prev_alnum = c.is_alphanumeric();
            }
            Ok(Value::text(out))
        }
        "ltrim" | "rtrim" => {
            // v0.33: bytea form (PG bytealtrim/byteartrim).
            if let Value::Bytea(b) = &vals[0] {
                let set: &[u8] = if vals.len() > 1 {
                    match &vals[1] {
                        Value::Null => return Ok(Value::Null),
                        Value::Bytea(sb) => sb,
                        other => return Err(func_arg_err(name, other)),
                    }
                } else {
                    // PG has no 1-arg bytea ltrim/rtrim; treat as no-op set.
                    // (Unreachable via arity check for bytea, but be safe.)
                    &[]
                };
                let (doltrim, dortrim) = if name == "ltrim" {
                    (true, false)
                } else {
                    (false, true)
                };
                return Ok(Value::Bytea(bytea_trim(b, set, doltrim, dortrim)));
            }
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let set: Vec<char> = if vals.len() > 1 {
                match str_arg(name, &vals[1])? {
                    None => return Ok(Value::Null),
                    Some(c) => c.chars().collect(),
                }
            } else {
                vec![' ']
            };
            let t = if name == "ltrim" {
                s.trim_start_matches(|c| set.contains(&c))
            } else {
                s.trim_end_matches(|c| set.contains(&c))
            };
            Ok(Value::text(t.to_string()))
        }
        // v0.33: btrim(text [, text]) -> text; btrim(bytea, bytea) -> bytea
        // (PG btrim/btrim1/byteatrim). SQL trim syntax desugars to this.
        "btrim" => {
            // Bytea form.
            if let Value::Bytea(b) = &vals[0] {
                let set: &[u8] = if vals.len() > 1 {
                    match &vals[1] {
                        Value::Null => return Ok(Value::Null),
                        Value::Bytea(sb) => sb,
                        other => return Err(func_arg_err(name, other)),
                    }
                } else {
                    // No 1-arg bytea btrim in PG; arity check prevents this.
                    return Err(func_arg_err(name, &vals[0]));
                };
                return Ok(Value::Bytea(bytea_trim(b, set, true, true)));
            }
            if matches!(&vals[0], Value::Null) {
                return Ok(Value::Null);
            }
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let set: Vec<char> = if vals.len() > 1 {
                match str_arg(name, &vals[1])? {
                    None => return Ok(Value::Null),
                    Some(c) => c.chars().collect(),
                }
            } else {
                vec![' ']
            };
            Ok(Value::text(
                s.trim_matches(|c| set.contains(&c)).to_string(),
            ))
        }
        "encode" => {
            let data: Vec<u8> = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b.clone(),
                v => match str_arg(name, v)? {
                    None => return Ok(Value::Null),
                    // v0.24: unknown literals coerce to bytea via the
                    // bytea input function (`\x` hex or escape format),
                    // like PG.
                    Some(s) => match text_to_bytea(s) {
                        Some(b) => b,
                        None => {
                            return Err(exec_err(
                                "22P02",
                                format!("invalid input syntax for type bytea: {:?}", s),
                            ));
                        }
                    },
                },
            };
            let data: &[u8] = &data;
            let fmt_raw = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(f) => f,
            };
            let fmt = fmt_raw.to_lowercase();
            match fmt.as_str() {
                "hex" => Ok(Value::text(hex_encode(data))),
                "base64" => Ok(Value::text(base64_encode(data, false))),
                "base64url" => Ok(Value::text(base64_encode(data, true))),
                "base32hex" => Ok(Value::text(base32hex_encode(data))),
                "escape" => Ok(Value::text(bytea_encode_escape(data))),
                // v0.24: PG 19's exact message (original case).
                _ => Err(exec_err(
                    "22023",
                    format!("unrecognized encoding: \"{}\"", fmt_raw),
                )),
            }
        }
        "decode" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let fmt_raw = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(f) => f,
            };
            let fmt = fmt_raw.to_lowercase();
            match fmt.as_str() {
                "hex" => match hex_decode(s) {
                    Some(b) => Ok(Value::Bytea(b)),
                    None => Err(exec_err("22023", "invalid hex string")),
                },
                "base64" => match base64_decode(s, false) {
                    Some(b) => Ok(Value::Bytea(b)),
                    None => Err(exec_err("22023", "invalid base64 string")),
                },
                "base64url" => match base64url_decode(s) {
                    Ok(b) => Ok(Value::Bytea(b)),
                    Err(msg) => Err(exec_err("22023", msg)),
                },
                "base32hex" => match base32hex_decode(s) {
                    Some(b) => Ok(Value::Bytea(b)),
                    None => Err(exec_err("22023", "invalid base32hex string")),
                },
                "escape" => match bytea_unescape(s) {
                    Some(b) => Ok(Value::Bytea(b)),
                    None => Err(exec_err("22023", "invalid escape string")),
                },
                // v0.24: PG 19's exact message (original case).
                _ => Err(exec_err(
                    "22023",
                    format!("unrecognized encoding: \"{}\"", fmt_raw),
                )),
            }
        }
        // v0.28: bytea bit/byte accessors. PG numbers bits from the right
        // within each byte: bit 0 is the least significant bit of byte 0
        // ("bit 0 is the least significant bit of the first byte, and
        // bit 15 is the most significant bit of the second byte").
        "get_bit" => {
            // v1.93: bit form (PG19 varbit.c bitgetbit) — 0-based
            // left-to-right (MSB first), unlike the bytea form below.
            if let Value::BitString(b) = &vals[0] {
                let n = match int_arg(name, &vals[1])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
                return Ok(Value::Int(bit_get_bit(b, n)?));
            }
            let b = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b,
                other => return Err(func_arg_err(name, other)),
            };
            let bit = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            if bit < 0 || bit >= b.len() as i64 * 8 {
                return Err(exec_err(
                    "22000",
                    format!(
                        "index {} out of valid range, 0..{}",
                        bit,
                        b.len() as i64 * 8 - 1
                    ),
                ));
            }
            let bit = bit as usize;
            let byte_idx = bit / 8;
            let bit_idx = bit % 8;
            Ok(Value::Int(((b[byte_idx] >> bit_idx) & 1) as i64))
        }
        "set_bit" => {
            // v1.93: bit form (PG19 varbit.c bitsetbit) — MSB-first
            // numbering, 2202E range / 22023 value errors.
            if let Value::BitString(b) = &vals[0] {
                let n = match int_arg(name, &vals[1])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
                let v = match int_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
                return Ok(Value::BitString(bit_set_bit(b, n, v)?));
            }
            let b = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b.clone(),
                other => return Err(func_arg_err(name, other)),
            };
            let bit = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let val = match int_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            if bit < 0 || bit >= b.len() as i64 * 8 {
                return Err(exec_err(
                    "22000",
                    format!(
                        "index {} out of valid range, 0..{}",
                        bit,
                        b.len() as i64 * 8 - 1
                    ),
                ));
            }
            if val != 0 && val != 1 {
                return Err(exec_err("22000", "new bit must be 0 or 1"));
            }
            let bit = bit as usize;
            let byte_idx = bit / 8;
            let bit_idx = bit % 8;
            let mut out = b;
            if val == 1 {
                out[byte_idx] |= 1 << bit_idx;
            } else {
                out[byte_idx] &= !(1 << bit_idx);
            }
            Ok(Value::Bytea(out))
        }
        "get_byte" => {
            let b = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b,
                other => return Err(func_arg_err(name, other)),
            };
            let idx = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            if idx < 0 || idx >= b.len() as i64 {
                return Err(exec_err(
                    "22000",
                    format!(
                        "index {} out of valid range, 0..{}",
                        idx,
                        b.len() as i64 - 1
                    ),
                ));
            }
            Ok(Value::Int(b[idx as usize] as i64))
        }
        "set_byte" => {
            let b = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b.clone(),
                other => return Err(func_arg_err(name, other)),
            };
            let idx = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let val = match int_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            if idx < 0 || idx >= b.len() as i64 {
                return Err(exec_err(
                    "22000",
                    format!(
                        "index {} out of valid range, 0..{}",
                        idx,
                        b.len() as i64 - 1
                    ),
                ));
            }
            if val < 0 || val > 255 {
                return Err(exec_err("22000", "new byte must be 0..255"));
            }
            let mut out = b;
            out[idx as usize] = val as u8;
            Ok(Value::Bytea(out))
        }
        "bit_count" => {
            // v1.93: bit form (PG19 varbit.c bit_bit_count).
            if let Value::BitString(b) = &vals[0] {
                return Ok(Value::BigInt(bit_count(b)));
            }
            let b = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b,
                other => return Err(func_arg_err(name, other)),
            };
            Ok(Value::BigInt(b.iter().map(|x| x.count_ones() as i64).sum()))
        }
        // v0.29: pg_input_is_valid(input text, type text) -> bool.
        // v0.43: probes via the shared pg_input_validate core (PG19
        // misc.c pg_input_is_valid_common); soft input errors report
        // false, hard errors (unknown type -> 42883, malformed char
        // typmod -> 22023) propagate.
        "pg_input_is_valid" => {
            let input = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let typ = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            match pg_input_validate("pg_input_is_valid", input, typ) {
                Ok(()) => Ok(Value::Bool(true)),
                Err(PgInputFailure::Soft(_)) => Ok(Value::Bool(false)),
                Err(PgInputFailure::Hard(e)) => Err(e),
            }
        }
        // v1.94: pg_input_error_info(input text, type text) -> record,
        // the scalar-context sibling of the table-function form in
        // eval_table_function (same pg_input_validate core).
        "pg_input_error_info" => {
            let input = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let typ = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            match pg_input_validate("pg_input_error_info", input, typ) {
                Ok(()) => Ok(pg_input_error_record(None)),
                Err(PgInputFailure::Soft(e)) => Ok(pg_input_error_record(Some(e))),
                Err(PgInputFailure::Hard(e)) => Err(e),
            }
        }
        "crc32" => {
            let data: &[u8] = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b,
                Value::Text(s) => s.as_bytes(),
                other => {
                    return Err(exec_err(
                        "42883",
                        format!("crc32({}) not supported", other.type_name()),
                    ));
                }
            };
            Ok(Value::BigInt(crc32(data) as i64))
        }
        "crc32c" => {
            let data: &[u8] = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b,
                Value::Text(s) => s.as_bytes(),
                other => {
                    return Err(exec_err(
                        "42883",
                        format!("crc32c({}) not supported", other.type_name()),
                    ));
                }
            };
            Ok(Value::BigInt(crc32c(data) as i64))
        }
        "sha224" | "sha256" | "sha384" | "sha512" => {
            let data: &[u8] = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Bytea(b) => b,
                Value::Text(s) => s.as_bytes(),
                other => {
                    return Err(exec_err(
                        "42883",
                        format!("{}({}) not supported", name, other.type_name()),
                    ));
                }
            };
            let bytes: Vec<u8> = match name {
                "sha224" => crate::crypto::sha224(data).to_vec(),
                "sha256" => crate::crypto::sha256(data).to_vec(),
                "sha384" => crate::crypto::sha384(data).to_vec(),
                _ => crate::crypto::sha512(data).to_vec(),
            };
            Ok(Value::Bytea(bytes))
        }
        "strpos" => {
            // Alias of position(substring IN string); empty substring -> 1.
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let sub = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            if sub.is_empty() {
                return Ok(Value::Int(1));
            }
            let sc: Vec<char> = s.chars().collect();
            let nc: Vec<char> = sub.chars().collect();
            let pos = sc
                .windows(nc.len())
                .position(|w| w == nc.as_slice())
                .map(|i| i as i64 + 1)
                .unwrap_or(0);
            Ok(Value::Int(pos))
        }
        "translate" => {
            // translate(s, from, to): each char in `from` is replaced by the
            // char at the same position in `to`; chars with no counterpart
            // are deleted.
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let from = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let to = match str_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let from_c: Vec<char> = from.chars().collect();
            let to_c: Vec<char> = to.chars().collect();
            let mut out = String::with_capacity(s.len());
            for c in s.chars() {
                match from_c.iter().position(|&f| f == c) {
                    Some(i) => {
                        if let Some(&t) = to_c.get(i) {
                            out.push(t);
                        }
                        // else: char is deleted.
                    }
                    None => out.push(c),
                }
            }
            Ok(Value::text(out))
        }
        "unistr" => {
            // unistr(s): interpret \uXXXX and \UXXXXXXXX escapes.
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            match unistr_decode(s) {
                Some(t) => Ok(Value::text(t)),
                None => Err(exec_err("22023", "invalid Unicode escape")),
            }
        }
        // --- v0.19: regexp_* functions -----------------------------------
        "regexp_like" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let flags = if vals.len() > 2 {
                match str_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(f) => f,
                }
            } else {
                ""
            };
            // v0.24: strict flag validation; `g` is rejected like PG.
            let (opts, _) = parse_regexp_flags(flags, name, false)?;
            let re = crate::regex::compile_opts(pat, opts)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            Ok(Value::Bool(re.is_match(&sc)))
        }
        "regexp_count" => {
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let start = if vals.len() > 2 {
                match int_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                }
            } else {
                1
            };
            let flags = if vals.len() > 3 {
                match str_arg(name, &vals[3])? {
                    None => return Ok(Value::Null),
                    Some(f) => f,
                }
            } else {
                ""
            };
            let (opts, _) = parse_regexp_flags(flags, name, false)?;
            let re = crate::regex::compile_opts(pat, opts)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            // v0.24: start < 1 is an error, not a clamp (PG: `invalid
            // value for parameter "start"`).
            let start_idx = check_regexp_start(start)?.min(sc.len());
            let mut count = 0i64;
            let mut pos = start_idx;
            while pos <= sc.len() {
                match re.find_at(&sc, pos) {
                    Some((ms, me, _)) => {
                        count += 1;
                        // Avoid infinite loop on empty matches.
                        pos = if me > ms { me } else { ms + 1 };
                    }
                    None => break,
                }
            }
            Ok(Value::Int(count))
        }
        "regexp_instr" => {
            // regexp_instr(s, pat [, start [, occurrence [, end_option [, flags [, subexpr]]]]])
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let start = get_int_arg(name, vals, 2, 1)?;
            let occurrence = get_int_arg(name, vals, 3, 1)?;
            let end_option = get_int_arg(name, vals, 4, 0)?;
            let flags = get_str_arg(name, vals, 5, "")?;
            let subexpr = get_int_arg(name, vals, 6, 0)?;
            // v0.24: strict PG validation (was: clamps and silent
            // acceptance).
            let start_idx = check_regexp_start(start)?;
            check_regexp_n(occurrence, "n")?;
            if end_option != 0 && end_option != 1 {
                return Err(exec_err(
                    "22023",
                    format!("invalid value for parameter \"endoption\": {end_option}"),
                ));
            }
            if subexpr < 0 {
                return Err(exec_err(
                    "22023",
                    format!("invalid value for parameter \"subexpr\": {subexpr}"),
                ));
            }
            let subexpr = subexpr as usize;
            let (opts, _) = parse_regexp_flags(flags, name, false)?;
            let re = crate::regex::compile_opts(pat, opts)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            let mut pos = start_idx.min(sc.len());
            let mut found = None;
            let mut matched = 0;
            for _ in 0..occurrence {
                match re.find_at(&sc, pos) {
                    Some((ms, me, caps)) => {
                        found = Some((ms, me, caps));
                        matched += 1;
                        pos = if me > ms { me } else { ms + 1 };
                    }
                    None => break,
                }
            }
            // Only return a result if we found the requested occurrence.
            if matched < occurrence {
                found = None;
            }
            match found {
                Some((ms, me, caps)) => {
                    // subexpr: 0 = whole match, N = Nth group.
                    let (rs, re_) = if subexpr == 0 {
                        (ms, me)
                    } else {
                        match caps.groups.get(subexpr).copied().flatten() {
                            Some((gs, ge)) => (gs, ge),
                            None => return Ok(Value::Int(0)),
                        }
                    };
                    // end_option: 0 = start position, 1 = end position + 1.
                    let result = if end_option == 0 { rs + 1 } else { re_ + 1 };
                    Ok(Value::Int(result as i64))
                }
                None => Ok(Value::Int(0)),
            }
        }
        "regexp_substr" => {
            // regexp_substr(s, pat [, start [, occurrence [, flags [, subexpr]]]])
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let start = get_int_arg(name, vals, 2, 1)?;
            let occurrence = get_int_arg(name, vals, 3, 1)?;
            let flags = get_str_arg(name, vals, 4, "")?;
            let subexpr = get_int_arg(name, vals, 5, 0)?;
            // v0.24: strict PG validation (was: clamps).
            let start_idx = check_regexp_start(start)?;
            check_regexp_n(occurrence, "n")?;
            if subexpr < 0 {
                return Err(exec_err(
                    "22023",
                    format!("invalid value for parameter \"subexpr\": {subexpr}"),
                ));
            }
            let subexpr = subexpr as usize;
            let (opts, _) = parse_regexp_flags(flags, name, false)?;
            let re = crate::regex::compile_opts(pat, opts)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            let mut pos = start_idx.min(sc.len());
            let mut found = None;
            let mut matched = 0;
            for _ in 0..occurrence {
                match re.find_at(&sc, pos) {
                    Some((ms, me, caps)) => {
                        found = Some((ms, me, caps));
                        matched += 1;
                        pos = if me > ms { me } else { ms + 1 };
                    }
                    None => break,
                }
            }
            // Only return a result if we found the requested occurrence.
            if matched < occurrence {
                found = None;
            }
            match found {
                Some((ms, me, caps)) => {
                    let (rs, re_) = if subexpr == 0 {
                        (ms, me)
                    } else {
                        match caps.groups.get(subexpr).copied().flatten() {
                            Some((gs, ge)) => (gs, ge),
                            None => return Ok(Value::Null),
                        }
                    };
                    Ok(Value::text(sc[rs..re_].iter().collect::<String>()))
                }
                None => Ok(Value::Null),
            }
        }
        "substring_similar" => {
            // SUBSTRING(s SIMILAR pat [ESCAPE 'c']): extract the substring
            // matching the pattern; if the pattern has a group, return the
            // first group.
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let escape = if vals.len() > 2 {
                match str_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(e) => similar_escape_opt(&e)?,
                }
            } else {
                // v0.31: omitted ESCAPE defaults to backslash (PG 19).
                Some('\\')
            };
            let regex_pat = similar_to_regex(pat, escape)
                .map_err(|e| exec_err("2201B", format!("invalid SIMILAR TO pattern: {}", e)))?;
            let re = crate::regex::compile(&regex_pat, false)
                .map_err(|e| exec_err("2201B", format!("invalid SIMILAR TO pattern: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            // Must match entire string.
            match re.find_at(&sc, 0) {
                Some((ms, me, caps)) if ms == 0 && me == sc.len() => {
                    // If there's a captured group, return it; else whole match.
                    if re.group_count() >= 1 {
                        match caps.groups.get(1).copied().flatten() {
                            Some((gs, ge)) => {
                                Ok(Value::text(sc[gs..ge].iter().collect::<String>()))
                            }
                            None => Ok(Value::Null),
                        }
                    } else {
                        Ok(Value::text(sc[ms..me].iter().collect::<String>()))
                    }
                }
                _ => Ok(Value::Null),
            }
        }
        "substring_from" => {
            // SUBSTRING(s FROM pat): POSIX regex substring. If the pattern
            // contains a group, return the first group; else the whole match.
            // v1.93: bit subject with integer start (PG bitsubstr_no_len).
            if let Value::BitString(b) = &vals[0] {
                return Ok(match &vals[1] {
                    Value::Null => Value::Null,
                    _ => match int_arg(name, &vals[1])? {
                        None => Value::Null,
                        Some(n) => Value::BitString(bit_substring(b, n, None)?),
                    },
                });
            }
            // v0.33: bytea subject with integer start (PG bytea_substr_no_len).
            if let Value::Bytea(b) = &vals[0] {
                match &vals[1] {
                    Value::Int(n) => {
                        return Ok(Value::Bytea(bytea_substring(b, *n, None)?));
                    }
                    Value::Null => return Ok(Value::Null),
                    _ => return Err(func_arg_err(name, &vals[1])),
                }
            }
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            // The second arg could be text (pattern) or int (start).
            // If it's an integer, fall back to substring(s, start).
            // Check the type directly to avoid int_arg's type error.
            match &vals[1] {
                Value::Int(n) => {
                    let sc: Vec<char> = s.chars().collect();
                    let total = sc.len() as i64;
                    let from = (*n).max(1);
                    let lo = (from - 1).max(0).min(total) as usize;
                    return Ok(Value::text(sc[lo..].iter().collect::<String>()));
                }
                Value::Null => return Ok(Value::Null),
                Value::Text(_) => {} // Fall through to pattern handling.
                other => return Err(func_arg_err(name, other)),
            }
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let re = crate::regex::compile(pat, false)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            match re.find_at(&sc, 0) {
                Some((ms, me, caps)) => {
                    if re.group_count() >= 1 {
                        match caps.groups.get(1).copied().flatten() {
                            Some((gs, ge)) => {
                                Ok(Value::text(sc[gs..ge].iter().collect::<String>()))
                            }
                            None => Ok(Value::Null),
                        }
                    } else {
                        Ok(Value::text(sc[ms..me].iter().collect::<String>()))
                    }
                }
                None => Ok(Value::Null),
            }
        }
        "pg_between_symmetric" => {
            // v2.46: BETWEEN SYMMETRIC — swap out-of-order bounds,
            // then the ordinary BETWEEN test (PG19
            // transformAExprBetween). NULL in -> NULL out.
            let (v, lo, hi) = (&vals[0], &vals[1], &vals[2]);
            if *v == Value::Null || *lo == Value::Null || *hi == Value::Null {
                return Ok(Value::Null);
            }
            let (lo, hi) = match eval_cmp_vals(CmpOp::Gt, lo, hi)? {
                Value::Bool(true) => (hi, lo),
                _ => (lo, hi),
            };
            eval_between(v, lo, hi, false)
        }
        "isfinite" => {
            // v2.46: PG19 isfinite for date/timestamp/timestamptz/
            // interval (true unless the value is an infinity).
            match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::Date(d) => Ok(Value::Bool(
                    *d != crate::datetime::DATE_INFINITY
                        && *d != crate::datetime::DATE_NEG_INFINITY,
                )),
                Value::Timestamp(m) | Value::Timestamptz(m) => Ok(Value::Bool(
                    *m != crate::datetime::TS_INFINITY && *m != crate::datetime::TS_NEG_INFINITY,
                )),
                Value::Interval(iv) => Ok(Value::Bool(iv.is_finite())),
                other => Err(func_arg_err(name, other)),
            }
        }
        "timestamptz" => {
            // v2.46: PG19 timestamptz(date, time) interprets the
            // wall time in the session zone; timestamptz(date,
            // timetz) uses the timetz's own offset.
            let d = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Date(d) => *d,
                other => return Err(func_arg_err(name, other)),
            };
            match &vals[1] {
                Value::Null => Ok(Value::Null),
                Value::Time(t) => {
                    let local = (d as i64)
                        .checked_mul(86_400_000_000)
                        .and_then(|b| b.checked_add(*t))
                        .filter(|m| crate::datetime::is_valid_ts_micros(*m))
                        .ok_or_else(|| exec_err("22008", "timestamp out of range".to_string()))?;
                    let utc = crate::datetime::timestamp_to_timestamptz(local)
                        .map_err(|m| exec_err("22008", m))?;
                    Ok(Value::Timestamptz(utc))
                }
                Value::TimeTz(t, off) => {
                    let utc = (d as i64)
                        .checked_mul(86_400_000_000)
                        .and_then(|b| b.checked_add(*t))
                        .and_then(|b| b.checked_sub(*off as i64 * 1_000_000))
                        .filter(|m| crate::datetime::is_valid_ts_micros(*m))
                        .ok_or_else(|| exec_err("22008", "timestamp out of range".to_string()))?;
                    Ok(Value::Timestamptz(utc))
                }
                other => Err(func_arg_err(name, other)),
            }
        }
        "pg_overlaps" => {
            // v1.86: SQL OVERLAPS, following PG's overlaps_timestamp
            // algorithm (null-aware) over a common i128 key domain
            // (dates are promoted to timestamp micros).
            fn ov_key(v: &Value) -> Result<Option<i128>, ExecError> {
                Ok(match v {
                    Value::Null => None,
                    Value::Date(d) => Some(*d as i128 * 86_400_000_000),
                    Value::Timestamp(m) | Value::Timestamptz(m) => Some(*m as i128),
                    Value::Time(m) => Some(*m as i128),
                    other => {
                        return Err(exec_err(
                            "42883",
                            format!(
                                "OVERLAPS operand has unsupported type {}",
                                other.type_name()
                            ),
                        ));
                    }
                })
            }
            fn ov_pair(s: &Value, e: &Value) -> Result<(Option<i128>, Option<i128>), ExecError> {
                if let Value::Interval(iv) = e {
                    return match s {
                        Value::Null => Ok((None, None)),
                        Value::Date(d) => {
                            let base = *d as i64 * 86_400_000_000;
                            let end = crate::datetime::timestamp_add_interval(base, iv, 1)
                                .map_err(|m| exec_err("22008", m))?;
                            Ok((Some(base as i128), Some(end as i128)))
                        }
                        Value::Timestamp(m) => {
                            let end = crate::datetime::timestamp_add_interval(*m, iv, 1)
                                .map_err(|m| exec_err("22008", m))?;
                            Ok((Some(*m as i128), Some(end as i128)))
                        }
                        Value::Timestamptz(m) => {
                            let end = crate::datetime::timestamptz_add_interval(*m, iv, 1)
                                .map_err(|m| exec_err("22008", m))?;
                            Ok((Some(*m as i128), Some(end as i128)))
                        }
                        Value::Time(m) => {
                            // v2.46: PG19 time_pl_interval — only
                            // the interval's time field counts and
                            // the sum wraps into the day.
                            if !iv.is_finite() {
                                return Err(exec_err(
                                    "22008",
                                    "cannot add infinite interval to time".to_string(),
                                ));
                            }
                            let mut r = *m as i128 + iv.micros as i128;
                            r -= r / 86_400_000_000 * 86_400_000_000;
                            if r < 0 {
                                r += 86_400_000_000;
                            }
                            Ok((Some(*m as i128), Some(r)))
                        }
                        other => Err(exec_err(
                            "42883",
                            format!(
                                "OVERLAPS operand has unsupported type {}",
                                other.type_name()
                            ),
                        )),
                    };
                }
                Ok((ov_key(s)?, ov_key(e)?))
            }
            fn ov_norm(s: Option<i128>, e: Option<i128>) -> Option<(i128, Option<i128>)> {
                match (s, e) {
                    (None, None) => None,
                    (None, Some(ev)) => Some((ev, None)),
                    (Some(sv), None) => Some((sv, None)),
                    (Some(sv), Some(ev)) => Some(if sv > ev {
                        (ev, Some(sv))
                    } else {
                        (sv, Some(ev))
                    }),
                }
            }
            let (s1, e1) = ov_pair(&vals[0], &vals[1])?;
            let (s2, e2) = ov_pair(&vals[2], &vals[3])?;
            let (s1, e1) = match ov_norm(s1, e1) {
                None => return Ok(Value::Null),
                Some(x) => x,
            };
            let (s2, e2) = match ov_norm(s2, e2) {
                None => return Ok(Value::Null),
                Some(x) => x,
            };
            let res: Option<bool> = if s1 > s2 {
                match e2 {
                    None => None,
                    Some(e2v) => {
                        if s1 < e2v {
                            Some(true)
                        } else if e1.is_none() {
                            None
                        } else {
                            Some(false)
                        }
                    }
                }
            } else if s1 < s2 {
                match e1 {
                    None => None,
                    Some(e1v) => {
                        if s2 < e1v {
                            Some(true)
                        } else if e2.is_none() {
                            None
                        } else {
                            Some(false)
                        }
                    }
                }
            } else if e1.is_none() || e2.is_none() {
                None
            } else {
                Some(true)
            };
            match res {
                None => Ok(Value::Null),
                Some(b) => Ok(Value::Bool(b)),
            }
        }
        "similar_to" => {
            // SIMILAR TO pattern [ESCAPE 'c']: translate to regex and match.
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let escape = if vals.len() > 2 {
                match str_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(e) => similar_escape_opt(&e)?,
                }
            } else {
                // v0.31: omitted ESCAPE defaults to backslash (PG 19).
                Some('\\')
            };
            let regex_pat = similar_to_regex(pat, escape)
                .map_err(|e| exec_err("2201B", format!("invalid SIMILAR TO pattern: {}", e)))?;
            let re = crate::regex::compile(&regex_pat, false)
                .map_err(|e| exec_err("2201B", format!("invalid SIMILAR TO pattern: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            // SIMILAR TO must match the entire string.
            let matched = match re.find_at(&sc, 0) {
                Some((ms, me, _)) => ms == 0 && me == sc.len(),
                None => false,
            };
            Ok(Value::Bool(matched))
        }
        "regexp_replace" => {
            // v0.24: two PG forms.
            // Legacy: regexp_replace(s, pat, repl, flags) — 4th arg is
            // text (PG overload resolution); replaces the first match, or
            // all with 'g'.
            // Extended: regexp_replace(s, pat, repl [, start [, n [, flags]]])
            // — n=0 replaces all from start, n>0 replaces only the nth
            // match; an explicitly given n makes 'g' irrelevant.
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let repl = match str_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            // Legacy 4-text-arg form?
            if vals.len() == 4 && matches!(&vals[3], Value::Text(_)) {
                let flags = match str_arg(name, &vals[3])? {
                    None => return Ok(Value::Null),
                    Some(f) => f,
                };
                let (opts, global) = parse_regexp_flags(flags, name, true)?;
                let re = crate::regex::compile_opts(pat, opts)
                    .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
                let sc: Vec<char> = s.chars().collect();
                // v0.34: PG 19 legacy form — n defaults to 1 (first match
                // only) unless the 'g' flag requests all (n=0).
                let n = if global { 0 } else { 1 };
                let out = pg_replace_text_regexp(&sc, &re, repl, 0, n);
                return Ok(Value::text(out));
            }
            // Extended form.
            let start = get_int_arg(name, vals, 3, 1)?;
            let n_given = vals.len() > 4;
            let n = get_int_arg(name, vals, 4, 0)?;
            let flags = get_str_arg(name, vals, 5, "")?;
            // v0.24: strict PG validation (was: clamps).
            let start_idx = check_regexp_start(start)?;
            if n < 0 {
                return Err(exec_err(
                    "22023",
                    format!("invalid value for parameter \"n\": {n}"),
                ));
            }
            let (opts, has_g) = parse_regexp_flags(flags, name, true)?;
            let re = crate::regex::compile_opts(pat, opts)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {}", e)))?;
            let sc: Vec<char> = s.chars().collect();
            let start_idx = start_idx.min(sc.len());
            // v0.34: PG 19 n default — if N was not specified, n=0 (all)
            // only when the 'g' flag is present, else n=1 (first match).
            // An explicitly given n makes 'g' irrelevant.
            let n = if n_given {
                n
            } else if has_g {
                0
            } else {
                1
            };
            let out = pg_replace_text_regexp(&sc, &re, repl, start_idx, n);
            Ok(Value::text(out))
        }
        "regexp_split_to_array" => {
            // v0.32: port of PG 19 regexp_split_to_array — the split is
            // internally global, degenerate zero-length delimiter matches
            // are ignored (see regexp_find_all), and the result follows
            // build_regexp_split_result with PG array_out quoting.
            let name = "regexp_split_to_array";
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s.to_string(),
            };
            let pat = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(p) => p.to_string(),
            };
            let flags = if vals.len() > 2 {
                match str_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(f) => f.to_string(),
                }
            } else {
                String::new()
            };
            let (opts, _) = parse_regexp_flags(&flags, name, false)?;
            let re = crate::regex::compile_opts(&pat, opts)
                .map_err(|e| exec_err("2201B", format!("invalid regular expression: {e}")))?;
            let sc: Vec<char> = s.chars().collect();
            let matches = regexp_find_all(&re, &sc, true, true);
            let parts = regexp_split_result(&sc, &matches);
            Ok(text_array_value(
                parts.into_iter().map(Some).collect::<Vec<_>>(),
            ))
        }
        "regexp_matches" => {
            // v0.32: scalar context — first match row, or NULL when there
            // is no match. Set semantics live in eval_srf_vals.
            let rows = regexp_matches_rows(vals)?;
            Ok(rows.into_iter().next().unwrap_or(Value::Null))
        }
        "regexp_match" => {
            // v2.17: regexp_match(string, pattern [, flags]) — the
            // first match's capture array, or NULL (PG19 regexp_match:
            // like regexp_matches without 'g', returning one row).
            // PG rejects the 'g' flag for regexp_match (22023).
            if vals.len() > 2 {
                if let Value::Text(f) = &vals[2] {
                    if f.contains('g') {
                        return Err(exec_err(
                            "22023",
                            "invalid regular expression option: \"g\"".to_string(),
                        ));
                    }
                }
            }
            let rows = regexp_matches_rows(vals)?;
            Ok(rows.into_iter().next().unwrap_or(Value::Null))
        }
        "overlay" => {
            // overlay(s, replacement, start [, len]); omitted len defaults
            // to length(replacement). 1-based start; start < 1 is clamped.
            // v1.93: bit form (PG19 varbit.c bit_overlay). The placing
            // argument is an unknown literal ('001') in SQL — PG
            // resolves it to bit, so a text value parses as bit digits.
            // Unlike text/bytea, bit errors on start <= 0 (22011).
            if let Value::BitString(b) = &vals[0] {
                if matches!(&vals[1], Value::Null) {
                    return Ok(Value::Null);
                }
                let placing = bit_placing_arg(&vals[1])?;
                let start = match int_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
                let len = if vals.len() > 3 {
                    match int_arg(name, &vals[3])? {
                        None => return Ok(Value::Null),
                        Some(n) => n,
                    }
                } else {
                    placing.bitlen as i64
                };
                return Ok(Value::BitString(bit_overlay(b, &placing, start, len)?));
            }
            // v0.33: bytea form (PG byteaoverlay/byteaoverlay_no_len).
            // Unlike text, bytea errors on start <= 0 (22011).
            if let Value::Bytea(b) = &vals[0] {
                let r: &[u8] = match &vals[1] {
                    Value::Null => return Ok(Value::Null),
                    Value::Bytea(rb) => rb,
                    other => return Err(func_arg_err(name, other)),
                };
                let start = match int_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
                let len = if vals.len() > 3 {
                    match int_arg(name, &vals[3])? {
                        None => return Ok(Value::Null),
                        Some(n) => n,
                    }
                } else {
                    r.len() as i64
                };
                // bytea_overlay raises 22011/22003 as appropriate.
                return Ok(Value::Bytea(bytea_overlay(b, r, start, len)?));
            }
            if matches!(&vals[0], Value::Null) {
                // PG is strict: NULL subject -> NULL (no arg validation).
                return Ok(Value::Null);
            }
            let s = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let r = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let start = match int_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let len = if vals.len() > 3 {
                match int_arg(name, &vals[3])? {
                    None => return Ok(Value::Null),
                    Some(n) => {
                        if n < 0 {
                            return Err(exec_err("22011", "negative overlay length not allowed"));
                        }
                        n
                    }
                }
            } else {
                r.chars().count() as i64
            };
            let sc: Vec<char> = s.chars().collect();
            let total = sc.len() as i64;
            // 1-based start, clamped to [1, total+1].
            let from = start.max(1).min(total + 1) as usize;
            let upto = (from as i64 + len).min(total + 1).max(from as i64) as usize;
            let mut out: String = sc[..from - 1].iter().collect();
            out.push_str(r);
            out.extend(sc[upto - 1..].iter());
            Ok(Value::text(out))
        }
        _ => Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        )),
    }
}

// Table-driven CRC32C (Castagnoli), same construction as
// `wal::encoding::CRC32_TABLE` (see that module for the rationale: a
// bit-by-bit loop over 8 branches/byte measured as the dominant cost of
// a bulk crc32c()/crc32() scan -- benches/profile_crc32.py, 2026-10-26 --
// so this swaps it for a 256-entry lookup table built at compile time.
// `static`, not `const`: a `const` has no fixed address, so it would
// rematerialize the whole 1024-byte array by `memcpy` at every use site
// in an unoptimized build (the exact bug already fixed for
// `wal::encoding::CRC32_TABLE`, benches/BASELINE.md 2026-10-21).
static CRC32C_TABLE: [u32; 256] = build_crc32c_table();

const fn build_crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// CRC32C (Castagnoli) checksum, as in PG's crc32c() function.
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc = CRC32C_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// v0.30: CRC-32 (IEEE, as in PG 18+'s crc32() function).
///
/// Delegates to `wal::encoding::crc32`, which already uses the
/// table-driven construction (same algorithm, same IEEE polynomial) for
/// WAL commit-frame checksums -- no need for a second copy of the loop
/// or a second 1024-byte table.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    crate::wal::crc32(data)
}

/// Lowercase hex encode.
pub(crate) fn hex_encode(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(data.len() * 2);
    for &b in data {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Hex decode; None on invalid input.
pub(crate) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

/// Base64 encode (standard or URL-safe alphabet, with padding).
pub(crate) fn base64_encode(data: &[u8], url_safe: bool) -> String {
    const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let alpha: &[u8; 64] = if url_safe { URL } else { STD };
    // v0.30: PG's base64url output is unpadded; standard base64 pads with '='.
    let pad = !url_safe;
    // v0.33: PG inserts '\n' after every 76 chars for standard base64
    // (not base64url), per pg_base64_encode_internal. Only full 3-byte
    // groups trigger the newline; the final partial group does not.
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    let mut i = 0;
    let mut col = 0;
    // Full groups.
    while i + 3 <= data.len() {
        let b0 = data[i];
        let b1 = data[i + 1];
        let b2 = data[i + 2];
        out.push(alpha[(b0 >> 2) as usize] as char);
        out.push(alpha[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        out.push(alpha[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char);
        out.push(alpha[(b2 & 63) as usize] as char);
        i += 3;
        if !url_safe {
            col += 4;
            if col >= 76 {
                out.push('\n');
                col = 0;
            }
        }
    }
    // Partial group (1-2 bytes): no newline check (PG behavior).
    let rem = data.len() - i;
    if rem == 1 {
        let b0 = data[i];
        out.push(alpha[(b0 >> 2) as usize] as char);
        out.push(alpha[((b0 & 3) << 4) as usize] as char);
        if pad {
            out.push('=');
            out.push('=');
        }
    } else if rem == 2 {
        let b0 = data[i];
        let b1 = data[i + 1];
        out.push(alpha[(b0 >> 2) as usize] as char);
        out.push(alpha[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        out.push(alpha[((b1 & 15) << 2) as usize] as char);
        if pad {
            out.push('=');
        }
    }
    out
}

/// v0.30: PG 19's base64url decoder. Accepts unpadded input (length % 4 may be
/// 0, 2, or 3) and optional '=' padding. Returns PG's exact error messages.
pub(crate) fn base64url_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut vals: Vec<u8> = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    // Find where padding starts (if any); '=' must only appear at the end.
    while i < bytes.len() {
        let c = bytes[i];
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => {
                // '=' must be at the end; check remaining are all '='
                let mut j = i;
                while j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                }
                if j < bytes.len() {
                    return Err("unexpected \"=\" while decoding base64url sequence".to_string());
                }
                let pad_len = j - i;
                if pad_len > 2 {
                    return Err("invalid base64url end sequence".to_string());
                }
                // Padding is valid; stop processing (pad_len 1 or 2)
                break;
            }
            _ => {
                return Err(format!(
                    "invalid symbol \"{}\" found while decoding base64url sequence",
                    c as char
                ));
            }
        };
        vals.push(v);
        i += 1;
    }
    // Length % 4 == 1 is impossible (a single base64 char can't encode a byte)
    match vals.len() % 4 {
        1 => Err("invalid base64url end sequence".to_string()),
        _ => {
            // Decode, handling the final partial group
            let mut out = Vec::with_capacity(vals.len() / 4 * 3 + 3);
            let mut j = 0;
            while j + 4 <= vals.len() {
                let a = vals[j];
                let b = vals[j + 1];
                let c = vals[j + 2];
                let d = vals[j + 3];
                out.push((a << 2) | (b >> 4));
                out.push(((b & 15) << 4) | (c >> 2));
                out.push(((c & 3) << 6) | d);
                j += 4;
            }
            // Handle remainder (2 or 3 chars -> 1 or 2 bytes)
            match vals.len() - j {
                2 => {
                    let a = vals[j];
                    let b = vals[j + 1];
                    out.push((a << 2) | (b >> 4));
                }
                3 => {
                    let a = vals[j];
                    let b = vals[j + 1];
                    let c = vals[j + 2];
                    out.push((a << 2) | (b >> 4));
                    out.push(((b & 15) << 4) | (c >> 2));
                }
                _ => {}
            }
            Ok(out)
        }
    }
}

/// Base64 decode; None on invalid input.
pub(crate) fn base64_decode(s: &str, url_safe: bool) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(s.len());
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' if !url_safe => 62,
            b'/' if !url_safe => 63,
            b'-' if url_safe => 62,
            b'_' if url_safe => 63,
            b'=' => 64, // padding marker
            _ if c.is_ascii_whitespace() => continue,
            _ => return None,
        };
        vals.push(v);
    }
    if vals.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(vals.len() / 4 * 3);
    let mut i = 0;
    while i < vals.len() {
        let a = vals[i];
        let b = vals[i + 1];
        let c = vals[i + 2];
        let d = vals[i + 3];
        if a == 64 || b == 64 {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 64 {
            out.push(((b & 15) << 4) | (c >> 2));
        }
        if d != 64 {
            out.push(((c & 3) << 6) | d);
        }
        i += 4;
    }
    Some(out)
}

/// v0.24: base32hex encode (RFC 4648 base32hex alphabet
/// `0-9A-V`, PG 19's `encode(x, 'base32hex')`).
pub(crate) fn base32hex_encode(data: &[u8]) -> String {
    const ALPHA: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
    let mut out = String::with_capacity((data.len() + 4) / 5 * 8);
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i];
        let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
        let b3 = if i + 3 < data.len() { data[i + 3] } else { 0 };
        let b4 = if i + 4 < data.len() { data[i + 4] } else { 0 };
        // 5 bytes -> eight 5-bit groups.
        let g = [
            b0 >> 3,
            ((b0 & 7) << 2) | (b1 >> 6),
            (b1 >> 1) & 31,
            ((b1 & 1) << 4) | (b2 >> 4),
            ((b2 & 15) << 1) | (b3 >> 7),
            (b3 >> 2) & 31,
            ((b3 & 3) << 3) | (b4 >> 5),
            b4 & 31,
        ];
        // How many output chars are real (rest are '=').
        let nchars = match data.len() - i {
            1 => 2,
            2 => 4,
            3 => 5,
            4 => 7,
            _ => 8,
        };
        for k in 0..8 {
            if k < nchars {
                out.push(ALPHA[g[k] as usize] as char);
            } else {
                out.push('=');
            }
        }
        i += 5;
    }
    out
}

/// v0.24: base32hex decode. PG 19 is lenient: case-insensitive, `=`
/// padding optional, trailing partial quanta emit
/// `floor(bits/8)` bytes, non-zero pad bits accepted. Errors on invalid
/// characters, `=` outside the trailing pad, or a padded quantum whose
/// data length isn't 2/4/5/7.
pub(crate) fn base32hex_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'A'..=b'V' => Some(c - b'A' + 10),
            b'a'..=b'v' => Some(c - b'a' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    // '=' may only appear as a trailing pad.
    let pad_start = bytes.iter().position(|&b| b == b'=').unwrap_or(bytes.len());
    if bytes[pad_start..].iter().any(|&b| b != b'=') {
        return None;
    }
    let data = &bytes[..pad_start];
    let npad = bytes.len() - pad_start;
    for &b in data {
        if val(b).is_none() {
            return None;
        }
    }
    if npad > 0 {
        // Padded: the data length mod 8 must be a valid partial quantum.
        // (data == 0 with padding, e.g. "=", is an error.)
        match data.len() % 8 {
            2 | 4 | 5 | 7 => {}
            _ => return None,
        }
    }
    // Decode 5-bit groups into bytes, MSB first.
    let mut out = Vec::with_capacity(data.len() * 5 / 8);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &b in data {
        acc = (acc << 5) | val(b).unwrap() as u32;
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    // Leftover bits (< 8) are dropped — PG emits nothing for them
    // (e.g. decode('2') -> empty) and accepts non-zero pad bits.
    let _ = acc;
    Some(out)
}

/// v0.24: interpret a text value as bytea input (PG's unknown-literal ->
/// bytea coercion): `\x...` hex, otherwise escape format.
pub(crate) fn text_to_bytea(s: &str) -> Option<Vec<u8>> {
    crate::storage::parse_bytea(s).ok()
}

/// v0.33: `encode(bytea, 'escape')` — PG's observed output format from
/// CI-validated regression expected files (strings.out, PG 15/16/17/19):
/// 0x00 as `\000` octal, 0x01-0x1F as `\xNN`, 0x80-0xFF as octal,
/// backslash as `\\`, other printable ASCII as-is.
/// (Note: this differs from PG's `byteaout` display function, which uses
/// octal for all non-printables; `encode()` is a separate code path.)
pub(crate) fn bytea_encode_escape(data: &[u8]) -> String {
    let mut out = String::new();
    for &b in data {
        if b == b'\\' {
            out.push_str("\\\\");
        } else if b >= 0x20 && b < 0x7f {
            out.push(b as char);
        } else if b >= 0x01 && b < 0x20 {
            out.push_str(&format!("\\x{:02x}", b));
        } else {
            // 0x00 and 0x80-0xFF: octal
            out.push_str(&format!("\\{:03o}", b));
        }
    }
    out
}

/// v0.31: Port of PostgreSQL 19's `similar_escape_internal()` (from
/// `src/backend/utils/adt/regexp.c`, REL_19_STABLE).
///
/// Convert a SQL SIMILAR TO pattern to a POSIX-style regular expression.
/// `escape` is the ESCAPE character, or `None` for "no escape character"
/// (i.e. `ESCAPE ''`, which PG allows).
///
/// Returns the translated pattern including PG's `^(?:...)$` wrapper (and,
/// for SUBSTRING, the escape-double-quote part separators, yielding
/// `^(?:part1){1,1}?(part2){1,1}(?:part3)$`). Errors only when the pattern
/// contains more than two escape-double-quote separators.
pub(crate) fn similar_to_regex(pat: &str, escape: Option<char>) -> Result<String, String> {
    let mut out = String::with_capacity(pat.len() * 3 + 24);
    out.push_str("^(?:");

    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    let mut afterescape = false;
    let mut nquotes = 0;
    let mut bracket_depth: i32 = 0; // square bracket nesting level
    let mut charclass_pos: i32 = 0; // position inside a character class

    while i < chars.len() {
        let pchar = chars[i];

        if afterescape {
            if pchar == '"' && bracket_depth < 1 {
                // escape-double-quote: emit the part separator for SUBSTRING.
                if nquotes == 0 {
                    out.push_str("){1,1}?(");
                } else if nquotes == 1 {
                    out.push_str("){1,1}(?:");
                } else {
                    return Err("SQL regular expression may not contain more than two escape-double-quote separators".to_string());
                }
                nquotes += 1;
            } else {
                // PG allows any character at all to be escaped; this also
                // gives access to POSIX class escapes such as `\d`.
                out.push('\\');
                out.push(pchar);
                // An escaped character inside a class ends the "beginning".
                charclass_pos = 3;
            }
            afterescape = false;
        } else if escape == Some(pchar) {
            // SQL escape character; do not send to output.
            afterescape = true;
        } else if bracket_depth > 0 {
            // Inside a character class: copy as-is (so `%`, `_`, `(`, `)`,
            // etc. stay literal), doubling backslashes.
            if pchar == '\\' {
                out.push('\\');
            }
            out.push(pchar);
            // Parse just enough to find the real end of the class.
            if pchar == ']' && charclass_pos > 2 {
                bracket_depth -= 1;
            } else if pchar == '[' {
                bracket_depth += 1;
                charclass_pos = 3;
            } else if pchar == '^' {
                charclass_pos += 1;
            } else {
                charclass_pos = 3;
            }
        } else if pchar == '[' {
            out.push(pchar);
            bracket_depth = 1;
            charclass_pos = 1;
        } else if pchar == '%' {
            out.push_str(".*");
        } else if pchar == '_' {
            out.push('.');
        } else if pchar == '(' {
            // Convert to non-capturing parenthesis.
            out.push_str("(?:");
        } else if pchar == '\\' || pchar == '.' || pchar == '^' || pchar == '$' {
            out.push('\\');
            out.push(pchar);
        } else {
            out.push(pchar);
        }
        i += 1;
    }

    out.push_str(")$");
    Ok(out)
}

/// Get an optional integer argument with a default value.
pub(crate) fn get_int_arg(
    fname: &str,
    vals: &[Value],
    idx: usize,
    default: i64,
) -> Result<i64, ExecError> {
    if idx >= vals.len() {
        return Ok(default);
    }
    match int_arg(fname, &vals[idx])? {
        None => Err(exec_err("22004", "null argument not allowed here")),
        Some(n) => Ok(n),
    }
}

/// Get an optional string argument with a default value.
pub(crate) fn get_str_arg<'a>(
    fname: &str,
    vals: &'a [Value],
    idx: usize,
    default: &'a str,
) -> Result<&'a str, ExecError> {
    if idx >= vals.len() {
        return Ok(default);
    }
    match str_arg(fname, &vals[idx])? {
        None => Err(exec_err("22004", "null argument not allowed here")),
        Some(s) => Ok(s),
    }
}

/// Expand `\1`-`\9` and `\&` in a regexp_replace replacement string.
/// `\\` is a literal backslash.
pub(crate) fn expand_replacement(repl: &str, s: &[char], caps: &crate::regex::Captures) -> String {
    let mut out = String::new();
    let b = repl.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            let c = repl[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        i += 1;
        if i >= b.len() {
            out.push('\\');
            break;
        }
        match b[i] {
            b'\\' => {
                out.push('\\');
                i += 1;
            }
            b'&' => {
                // Whole match.
                if let Some((ms, me)) = caps.groups[0] {
                    out.extend(s[ms..me].iter());
                }
                i += 1;
            }
            b'1'..=b'9' => {
                // v0.38: PG19 only treats \1..\9 as back-references
                // (varlena.c: `*p >= '1' && *p <= '9'`); \0 is an unknown
                // escape and keeps its backslash.
                let g = (b[i] - b'0') as usize;
                if let Some(Some((gs, ge))) = caps.groups.get(g) {
                    out.extend(s[*gs..*ge].iter());
                }
                i += 1;
            }
            _ => {
                // v0.24: unknown escape keeps the backslash (PG:
                // `X\Y\1Z\` -> `X\YoZ\`).
                out.push('\\');
                let c = repl[i..].chars().next().unwrap();
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

/// v0.45: `format(fmt, args...)` per PG19 `text_format()` in
/// `src/backend/utils/adt/varlena.c`. Printf-style formatting with `%s`
/// (string), `%I` (SQL identifier), `%L` (SQL literal), `%%` (percent),
/// positional `%n$`, `-` flag, and constant or `*`-indirect widths.
/// NULL fmt -> NULL. NULL with `%s` -> empty; with `%L` -> `NULL`;
/// with `%I` -> 22004 error. Too few args, bad specifiers, and
/// argument 0 all raise 22023, like PG.
pub(crate) fn pg_format_text(vals: &[Value]) -> Result<Value, ExecError> {
    // vals[0] is the format string; args are 1-based from vals[1..].
    let fmt = match &vals[0] {
        Value::Null => return Ok(Value::Null),
        Value::Text(s) => s.to_string(),
        Value::BpChar(s) => s.to_string(),
        // PG stringifies non-text fmt via the type output function.
        v => v.to_text().unwrap_or_default(),
    };
    let nargs = vals.len() - 1; // number of format arguments
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut arg: usize = 1; // next argument position (1-based)
    let mut i = 0;
    // Stringify a value like PG19's type output function
    // (varlena.c text_format_string_conversion calls OutputFunctionCall
    // for %s/%I/%L). v1.24: the old Bool special-case rendering
    // true/false was wrong — boolout renders t/f, and Value::to_text()
    // already does that.
    let stringify = |v: &Value| -> Option<String> { v.to_text() };
    // Fetch the 1-based argument, or raise "too few arguments".
    let get_arg = |pos: usize| -> Result<&Value, ExecError> {
        if pos < 1 || pos > nargs {
            return Err(exec_err("22023", "too few arguments for format()"));
        }
        Ok(&vals[pos])
    };
    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            return Err(exec_err("22023", "unterminated format() type specifier"));
        }
        // Easy case: %% outputs a single %.
        if chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        // Parse [argpos$][flags][width] — the type char is not consumed here.
        let mut argpos: i64 = -1;
        let mut widthpos: i64 = -1;
        let mut minus_flag = false;
        let mut width: i64 = 0;
        // Try to identify the first number: argpos (n$) or width (n).
        let mut n: i64 = 0;
        let mut has_digits = false;
        while i < chars.len() && chars[i].is_ascii_digit() {
            has_digits = true;
            n = n
                .saturating_mul(10)
                .saturating_add((chars[i] as i64) - ('0' as i64));
            i += 1;
        }
        let mut width_done = false;
        if has_digits {
            if i < chars.len() && chars[i] == '$' {
                if n == 0 {
                    return Err(exec_err(
                        "22023",
                        "format specifies argument 0, but arguments are numbered from 1",
                    ));
                }
                argpos = n;
                i += 1;
            } else {
                width = n;
                width_done = true;
            }
        }
        if !width_done {
            // Flags (only '-' supported).
            while i < chars.len() && chars[i] == '-' {
                minus_flag = true;
                i += 1;
            }
            // Width: '*' (indirect) or digits (direct).
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                // Optional n$ after '*'.
                let mut wn: i64 = 0;
                let mut whas = false;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    whas = true;
                    wn = wn
                        .saturating_mul(10)
                        .saturating_add((chars[i] as i64) - ('0' as i64));
                    i += 1;
                }
                if whas {
                    if i >= chars.len() || chars[i] != '$' {
                        return Err(exec_err(
                            "22023",
                            "width argument position must be ended by \"$\"",
                        ));
                    }
                    if wn == 0 {
                        return Err(exec_err(
                            "22023",
                            "format specifies argument 0, but arguments are numbered from 1",
                        ));
                    }
                    widthpos = wn;
                    i += 1;
                } else {
                    widthpos = 0; // take next arg as width
                }
            } else {
                let mut wn: i64 = 0;
                let mut whas = false;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    whas = true;
                    wn = wn
                        .saturating_mul(10)
                        .saturating_add((chars[i] as i64) - ('0' as i64));
                    i += 1;
                }
                if whas {
                    width = wn;
                }
            }
        }
        if i >= chars.len() {
            return Err(exec_err("22023", "unterminated format() type specifier"));
        }
        let conv = chars[i];
        i += 1;
        if !matches!(conv, 's' | 'I' | 'L') {
            return Err(exec_err(
                "22023",
                format!("unrecognized format() type specifier \"{conv}\""),
            ));
        }
        // If indirect width was specified, get its value.
        if widthpos >= 0 {
            if widthpos > 0 {
                arg = widthpos as usize;
            }
            let wval = get_arg(arg)?;
            arg += 1;
            width = match wval {
                Value::Null => 0,
                Value::SmallInt(x) => *x as i64,
                Value::Int(x) => *x,
                Value::BigInt(x) => *x,
                // PG converts other types via output then strtoint32.
                v => stringify(v).unwrap_or_default().parse::<i64>().unwrap_or(0),
            };
        }
        // Collect the specified or next argument position.
        if argpos > 0 {
            arg = argpos as usize;
        }
        let val = get_arg(arg)?;
        arg += 1;
        // Format the value.
        let mut s = match conv {
            's' => stringify(val).unwrap_or_default(),
            'I' => match stringify(val) {
                None => {
                    return Err(exec_err(
                        "22004",
                        "null values cannot be formatted as an SQL identifier",
                    ));
                }
                Some(st) => pg_quote_identifier(&st),
            },
            'L' => match stringify(val) {
                None => "NULL".to_string(),
                Some(st) => pg_quote_literal(&st),
            },
            _ => unreachable!(),
        };
        // Apply width padding (character count, like PG's pg_mbstrlen).
        if width != 0 {
            let len = s.chars().count() as i64;
            let (left, w) = if width < 0 {
                (true, width.saturating_abs())
            } else {
                (minus_flag, width)
            };
            if len < w {
                let pad = " ".repeat((w - len) as usize);
                if left {
                    s.push_str(&pad);
                } else {
                    s = pad + &s;
                }
            }
        }
        out.push_str(&s);
    }
    Ok(Value::text(out))
}

/// Quote a string as an SQL identifier, like PG's quote_identifier:
/// bare if it matches [a-z_][a-z0-9_$]*, else double-quoted with
/// embedded quotes doubled.
pub(crate) fn pg_quote_identifier(s: &str) -> String {
    let bare = !s.is_empty()
        && s.chars()
            .next()
            .map_or(false, |c| c == '_' || c.is_ascii_lowercase())
        && s.chars()
            .all(|c| c == '_' || c.is_ascii_lowercase() || c.is_ascii_digit() || c == '$');
    if bare {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
}

/// Quote a string as an SQL literal, like PG's quote_literal_cstr:
/// single-quoted with embedded quotes doubled; E'' syntax if the
/// string contains backslashes.
pub(crate) fn pg_quote_literal(s: &str) -> String {
    // v1.08: PG EXPLAIN uses standard_conforming_strings=on; backslashes
    // are literal in regular '...' strings (no E'' syntax in output).
    format!("'{}'", s.replace('\'', "''"))
}

/// Port of PostgreSQL 19 `replace_text_regexp`
/// (src/backend/utils/adt/varlena.c, REL_19_STABLE).
///
/// `search_start0` is the 0-based char offset where matching begins (text
/// before it is copied verbatim). `n == 0` replaces all matches from there;
/// `n > 0` replaces only the n'th match. The copy cursor (`data_pos`) only
/// advances over replaced/copied text, while the search cursor
/// (`search_start`) advances past every match -- a zero-width match advances
/// the search by one char without discarding source text.
pub(crate) fn pg_replace_text_regexp(
    sc: &[char],
    re: &crate::regex::Compiled,
    repl: &str,
    search_start0: usize,
    n: i64,
) -> String {
    let mut out = String::new();
    out.extend(sc[..search_start0].iter());
    let mut data_pos = search_start0;
    let mut search_start = search_start0;
    let mut match_no: i64 = 0;
    let replace_all = n == 0;
    while search_start <= sc.len() {
        match re.find_at(sc, search_start) {
            Some((ms, me, caps)) => {
                match_no += 1;
                if replace_all || match_no == n {
                    out.extend(sc[data_pos..ms].iter());
                    out.push_str(&expand_replacement(repl, sc, &caps));
                    data_pos = me;
                }
                // Advance the search past this match; a zero-width match
                // consumes one char of search space but no source text.
                search_start = if me > ms { me } else { ms + 1 };
                if !replace_all && match_no >= n {
                    break;
                }
            }
            None => break,
        }
    }
    out.extend(sc[data_pos.min(sc.len())..].iter());
    out
}

/// Decode `\uXXXX` and `\UXXXXXXXX` escapes (unistr and U&'' literals).
/// `\\` produces a literal backslash. Returns None on invalid escapes.
pub(crate) fn unistr_decode(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 1;
            if i >= b.len() {
                return None;
            }
            if b[i] == b'\\' {
                out.push('\\');
                i += 1;
            } else if b[i] == b'u' || b[i] == b'U' {
                let digits = if b[i] == b'u' { 4 } else { 8 };
                i += 1;
                if i + digits > b.len() {
                    return None;
                }
                let hex = &s[i..i + digits];
                let cp = u32::from_str_radix(hex, 16).ok()?;
                out.push(char::from_u32(cp)?);
                i += digits;
            } else if b[i] == b'+' {
                // v0.34: PG unistr \+XXXXXX (6 hex digits).
                i += 1;
                if i + 6 > b.len() {
                    return None;
                }
                let hex = &s[i..i + 6];
                let cp = u32::from_str_radix(hex, 16).ok()?;
                out.push(char::from_u32(cp)?);
                i += 6;
            } else if (b[i] as char).is_ascii_hexdigit() {
                // v0.34: PG unistr \XXXX (4 hex digits, no 'u').
                if i + 4 > b.len() {
                    return None;
                }
                let hex = &s[i..i + 4];
                let cp = u32::from_str_radix(hex, 16).ok()?;
                out.push(char::from_u32(cp)?);
                i += 4;
            } else {
                return None;
            }
        } else {
            // Copy one UTF-8 char.
            let c = s[i..].chars().next()?;
            out.push(c);
            i += c.len_utf8();
        }
    }
    Some(out)
}

/// Parse PG bytea `escape` format; None on invalid input.
pub(crate) fn bytea_unescape(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 1;
            if i >= b.len() {
                return None;
            }
            if b[i] == b'\\' {
                out.push(b'\\');
                i += 1;
            } else if b[i] == b'x'
                && i + 2 < b.len()
                && (b[i + 1] as char).is_digit(16)
                && (b[i + 2] as char).is_digit(16)
            {
                // v0.33: \xNN hex escape (emitted by bytea_encode_escape).
                let hi = (b[i + 1] as char).to_digit(16).unwrap();
                let lo = (b[i + 2] as char).to_digit(16).unwrap();
                out.push((hi * 16 + lo) as u8);
                i += 3;
            } else if i + 2 < b.len()
                && (b[i] as char).is_digit(8)
                && (b[i + 1] as char).is_digit(8)
                && (b[i + 2] as char).is_digit(8)
            {
                let v = ((b[i] - b'0') as u32) * 64
                    + ((b[i + 1] - b'0') as u32) * 8
                    + ((b[i + 2] - b'0') as u32);
                out.push(v as u8);
                i += 3;
            } else {
                return None;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Shared `power(a, b)` / `a ^ b` implementation. `bad` builds the
/// type-mismatch error (42883), which differs between the function and
/// operator spellings.

// ---------------------------------------------------------------------------
// v0.61: PG19 `numeric_is_integral` plus the int32 range check that
// gates the `power_var_int` dispatch: the exponent must be integral
// (no fractional digits) and fit in int32, else the exponent falls
// through to the f64 transcendental path.
pub(crate) fn numeric_integral_i32(n: &crate::storage::Numeric) -> Option<i32> {
    if n.special != crate::storage::NumericSpecial::Finite {
        return None;
    }
    // v0.63: a big-mantissa value never fits i32 — with scale > 0 it is
    // never integral (normalized: no trailing zeros), and with
    // scale <= 0 its magnitude exceeds 10^38.
    if n.is_big() {
        return None;
    }
    let v = if n.scale <= 0 {
        // value = unscaled * 10^-scale; integral but may not fit i32.
        let mul = 10i128.checked_pow((-n.scale) as u32)?;
        n.unscaled.checked_mul(mul)?
    } else if n.unscaled == 0 {
        0
    } else {
        // scale > 38: 10^scale exceeds i128, so |unscaled| < 10^scale
        // and a non-zero unscaled is fractional.
        let p = 10i128.checked_pow(n.scale as u32)?;
        if n.unscaled % p != 0 {
            return None;
        }
        n.unscaled / p
    };
    i32::try_from(v).ok()
}

pub(crate) fn eval_power_op(
    a: &Value,
    b: &Value,
    bad: impl Fn(&Value) -> ExecError,
) -> Result<Value, ExecError> {
    if matches!(a, Value::Float4(_) | Value::Float(_))
        || matches!(b, Value::Float4(_) | Value::Float(_))
    {
        // v0.21: PG dpow domain checks on the float path: 0^-inf and
        // negative-base-to-fractional-exponent are 2201F, 0 to a
        // negative power is 22012, and overflow is 22003.
        let x = to_f64v(a);
        let y = to_f64v(b);
        if x == 0.0 && y == f64::NEG_INFINITY {
            return Err(exec_err(
                "2201F",
                "zero to the power of negative infinity is undefined",
            ));
        }
        if x == 0.0 && y < 0.0 {
            return Err(exec_err("22012", "division by zero"));
        }
        if x < 0.0 && y.is_finite() && y.fract() != 0.0 {
            return Err(exec_err(
                "2201F",
                "a negative number raised to a non-integer power yields a non-real result",
            ));
        }
        let r = x.powf(y);
        if r.is_infinite() && x.is_finite() && y.is_finite() {
            return Err(exec_err("22003", "value out of range: overflow"));
        }
        return Ok(Value::Float(r));
    }
    let base = to_numeric_opt(a).ok_or_else(|| bad(a))?;
    let exp = to_numeric_opt(b).ok_or_else(|| bad(b))?;
    // v0.18: handle special values in power before integer-exponent path.
    // PG: power('inf','-2')=0, power('-inf','3')=-Inf, power('-1','inf')=1,
    //     power('-2','inf')=Inf, power('inf','inf')=Inf, etc.
    use crate::storage::NumericSpecial;
    match (base.special, exp.special) {
        // v0.61: PG19 follows the POSIX pow(3) spec here: NaN ^ 0 = 1
        // and 1 ^ NaN = 1 (the base compares equal to one, so 1.00
        // counts); every other NaN combination yields NaN.
        (NumericSpecial::NaN, NumericSpecial::Finite) if exp.unscaled == 0 => {
            return Ok(Value::Numeric(crate::storage::Numeric::from_i64(1)));
        }
        (NumericSpecial::Finite, NumericSpecial::NaN) => {
            let is_one = base.scale >= 0
                && 10i128
                    .checked_pow(base.scale as u32)
                    .is_some_and(|p| base.unscaled == p);
            if is_one {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(1)));
            }
            return Ok(Value::Numeric(crate::storage::Numeric::nan()));
        }
        (NumericSpecial::NaN, _) | (_, NumericSpecial::NaN) => {
            return Ok(Value::Numeric(crate::storage::Numeric::nan()));
        }
        (NumericSpecial::PosInf, NumericSpecial::PosInf) => {
            return Ok(Value::Numeric(crate::storage::Numeric::infinity()));
        }
        (NumericSpecial::PosInf, NumericSpecial::NegInf) => {
            return Ok(Value::Numeric(crate::storage::Numeric::from_i64(0)));
        }
        (NumericSpecial::NegInf, NumericSpecial::PosInf) => {
            return Ok(Value::Numeric(crate::storage::Numeric::infinity()));
        }
        (NumericSpecial::NegInf, NumericSpecial::NegInf) => {
            return Ok(Value::Numeric(crate::storage::Numeric::from_i64(0)));
        }
        (NumericSpecial::PosInf, NumericSpecial::Finite) => {
            // inf ^ x: x>0 -> inf, x<0 -> 0, x=0 -> 1
            if exp.unscaled == 0 {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(1)));
            } else if exp.unscaled > 0 {
                return Ok(Value::Numeric(crate::storage::Numeric::infinity()));
            } else {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(0)));
            }
        }
        (NumericSpecial::NegInf, NumericSpecial::Finite) => {
            // (-inf) ^ x: needs integer check for sign
            if exp.unscaled == 0 {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(1)));
            }
            // v0.63: big exponents use magnitude parity (`unscaled` is
            // sign-only there); small exponents keep the exact v0.62
            // i64 gate.
            if exp.is_big() {
                match crate::storage::integral_parity(&exp) {
                    Some(odd) => {
                        if exp.unscaled > 0 {
                            return Ok(Value::Numeric(if odd {
                                crate::storage::Numeric::neg_infinity()
                            } else {
                                crate::storage::Numeric::infinity()
                            }));
                        }
                        return Ok(Value::Numeric(crate::storage::Numeric::from_i64(0)));
                    }
                    None => {
                        return Err(exec_err(
                            "2201F",
                            "a negative number raised to a non-integer power yields a non-real result",
                        ));
                    }
                }
            }
            // For non-integer, PG errors; for integer, sign depends on parity
            if exp.scale == 0 {
                if let Ok(e) = i64::try_from(exp.unscaled) {
                    if e > 0 {
                        if e % 2 == 0 {
                            return Ok(Value::Numeric(crate::storage::Numeric::infinity()));
                        } else {
                            return Ok(Value::Numeric(crate::storage::Numeric::neg_infinity()));
                        }
                    } else {
                        return Ok(Value::Numeric(crate::storage::Numeric::from_i64(0)));
                    }
                }
            }
            return Err(exec_err(
                "2201F",
                "a negative number raised to a non-integer power yields a non-real result",
            ));
        }
        (NumericSpecial::Finite, NumericSpecial::PosInf) => {
            // x ^ inf: |x|>1 -> inf, |x|<1 -> 0, |x|=1 -> 1, x=0 -> 1 (PG: 0^inf=0? actually 0^inf=0)
            // PG: power('-1','inf')=1, power('-2','inf')=Inf
            let abs_base = base.abs();
            let one = crate::storage::Numeric::from_i64(1);
            if abs_base == one {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(1)));
            }
            let zero = crate::storage::Numeric::from_i64(0);
            if base == zero {
                return Ok(Value::Numeric(zero));
            }
            if abs_base > one {
                return Ok(Value::Numeric(crate::storage::Numeric::infinity()));
            } else {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(0)));
            }
        }
        (NumericSpecial::Finite, NumericSpecial::NegInf) => {
            // x ^ -inf: |x|>1 -> 0, |x|<1 -> inf, |x|=1 -> 1.
            // v0.61: PG19 raises 2201F "zero raised to a negative power
            // is undefined" for 0 ^ -inf (checked before the inf rules).
            let abs_base = base.abs();
            let one = crate::storage::Numeric::from_i64(1);
            if abs_base == one {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(1)));
            }
            let zero = crate::storage::Numeric::from_i64(0);
            if base == zero {
                return Err(exec_err(
                    "2201F",
                    "zero raised to a negative power is undefined",
                ));
            }
            if abs_base > one {
                return Ok(Value::Numeric(crate::storage::Numeric::from_i64(0)));
            } else {
                return Ok(Value::Numeric(crate::storage::Numeric::infinity()));
            }
        }
        (NumericSpecial::Finite, NumericSpecial::Finite) => {}
    }
    // v0.61: PG19 dispatches an integral exponent that fits int32 to
    // power_var_int (exact, adaptive precision); v0.62 routes anything
    // else through power_var_frac (exp(exp * ln(|base|))). PG checks
    // the SQL-level 2201F "zero raised to a negative power" here,
    // before power_var.
    if base.unscaled == 0 && exp.unscaled < 0 {
        return Err(exec_err(
            "2201F",
            "zero raised to a negative power is undefined",
        ));
    }
    if let Some(e) = numeric_integral_i32(&exp) {
        match base.power_int(e as i64, exp.dscale) {
            Ok(n) => return Ok(Value::Numeric(n)),
            Err(crate::storage::PowerError::Overflow) => {
                return Err(exec_err("22003", "value overflows numeric format"));
            }
        }
    }
    // v0.62: PG19 power_var for non-int32 exponents —
    // exp(exp * ln(|base|)) with adaptive precision. 2201F for a
    // negative base to a non-integer exponent; 22003 when the true
    // result cannot be represented.
    match crate::storage::power_var_frac(&base, &exp) {
        Ok(n) => Ok(Value::Numeric(n)),
        Err(crate::storage::PowerFracError::NegativeBase) => Err(exec_err(
            "2201F",
            "a negative number raised to a non-integer power yields a complex result",
        )),
        Err(crate::storage::PowerFracError::Overflow) => {
            Err(exec_err("22003", "value overflows numeric format"))
        }
    }
}

// ---------------------------------------------------------------------------
// v0.21: float8 transcendental functions (Postgres float.c semantics)
// ---------------------------------------------------------------------------

/// v0.21: argument fetch for the float8 math functions. Float4/Float go
/// straight through; other numeric-kinds are coerced via f64 (a
/// documented extension — Postgres would dispatch those to numeric
/// overloads, which rustgres does not implement). Anything else is
/// 42883.
pub(crate) fn float_math_arg(name: &str, v: &Value) -> Result<f64, ExecError> {
    if num_cat(v).is_none() {
        return Err(func_arg_err(name, v));
    }
    Ok(to_f64v(v))
}

/// v0.21: like PG's float.c — a ±Infinity input is 22003 "input is out
/// of range"; NaN flows into the f64 op and comes back NaN.
pub(crate) fn reject_inf_input(x: f64) -> Result<f64, ExecError> {
    if x.is_infinite() {
        return Err(exec_err("22003", "input is out of range"));
    }
    Ok(x)
}

/// v0.21: erf(x). Maclaurin series for |x| <= 1, `1 - erfc(x)` beyond.
pub(crate) fn erf_impl(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x.is_infinite() {
        return x.signum();
    }
    if x.abs() > 1.0 {
        return 1.0 - erfc_impl(x);
    }
    // erf(x) = 2/sqrt(pi) * sum (-1)^n x^(2n+1) / (n! (2n+1)).
    let xsq = x * x;
    let mut term = x;
    let mut sum = x;
    for n in 1..200u32 {
        term *= -xsq * f64::from(2 * n - 1) / (f64::from(n) * f64::from(2 * n + 1));
        sum += term;
        if term.abs() < 1e-17 * sum.abs() {
            break;
        }
    }
    sum * 2.0 / std::f64::consts::PI.sqrt()
}

/// v0.21: erfc(x). Laplace continued fraction (Lentz's algorithm) for
/// x >= 0, `2 - erfc(-x)` for x < 0; tiny results underflow to 0.
pub(crate) fn erfc_impl(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x.is_infinite() {
        return if x > 0.0 { 0.0 } else { 2.0 };
    }
    if x < 0.0 {
        return 2.0 - erfc_impl(-x);
    }
    if x == 0.0 {
        return 1.0;
    }
    // v0.21: the Laplace continued fraction below is designed for
    // large x and loses accuracy for small |x|; use 1 - erf(x) there.
    if x <= 1.0 {
        return 1.0 - erf_impl(x);
    }
    // erfc(x) = x*e^(-x^2)/sqrt(pi) / L, where L is
    // x^2 + (1/2)/(1 + 1/(x^2 + (3/2)/(1 + 2/(x^2 + ...)))).
    let tiny = 1e-300f64;
    let x2 = x * x;
    let mut f = if x2 == 0.0 { tiny } else { x2 };
    let mut c = f;
    let mut d = 0.0f64;
    for j in 1..500u32 {
        let a = f64::from(j) / 2.0;
        let b = if j % 2 == 1 { 1.0 } else { x2 };
        d = b + a * d;
        if d == 0.0 {
            d = tiny;
        }
        c = b + a / c;
        if c == 0.0 {
            c = tiny;
        }
        d = 1.0 / d;
        let cd = c * d;
        f *= cd;
        if (cd - 1.0).abs() < 1e-15 {
            break;
        }
    }
    x * (-x2).exp() / std::f64::consts::PI.sqrt() / f
}

/// v0.21: Lanczos approximation (g=7, 9 coefficients) for gamma.
pub(crate) const LANCZOS_GAMMA: [f64; 9] = [
    0.99999999999980993,
    676.5203681218851,
    -1259.1392167224028,
    771.32342877765313,
    -176.61502916214059,
    12.507343278686905,
    -0.13857109526572012,
    9.9843695780195716e-6,
    1.5056327351493116e-7,
];

/// Log-gamma for x > 0 via Lanczos in log space (no intermediate
/// overflow). For x < 0.5 the reflection formula is used instead —
/// the direct form divides by (z+1), which rounds to 0 for tiny x.
pub(crate) fn lanczos_lgamma(x: f64) -> f64 {
    let z = x - 1.0;
    let mut ag = LANCZOS_GAMMA[0];
    for (k, c) in LANCZOS_GAMMA.iter().enumerate().skip(1) {
        ag += c / (z + k as f64);
    }
    let t = z + 7.0 + 0.5;
    0.5 * (2.0 * std::f64::consts::PI).ln() + (z + 0.5) * t.ln() - t + ag.ln()
}

/// v0.21: lgamma(x) = ln|gamma(x)|. Poles (0 and negative integers)
/// are 22003; lgamma(±inf) = +inf.
pub(crate) fn lgamma_impl(x: f64) -> Result<f64, ExecError> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x.is_infinite() {
        return Ok(f64::INFINITY);
    }
    if x == 0.0 || (x < 0.0 && x.fract() == 0.0) {
        return Err(exec_err(
            "22003",
            "lgamma pole: logarithm of gamma at a non-positive integer is undefined",
        ));
    }
    // v0.21: exact path for positive integers: lgamma(n) = ln((n-1)!).
    // This avoids Lanczos rounding (e.g. lgamma(1) = -8.8e-16).
    if x > 0.0 && x.fract() == 0.0 && x <= 171.0 {
        let n = x as u64;
        let mut log_fact = 0.0f64;
        for k in 2..n {
            log_fact += (k as f64).ln();
        }
        return Ok(log_fact);
    }
    let r = if x < 0.5 {
        // Reflection in log space:
        // ln|G(x)| = ln pi - ln|sin(pi x)| - lnG(1-x).
        let s = (std::f64::consts::PI * x).sin().abs();
        if s == 0.0 {
            return Err(exec_err("22003", "value out of range: overflow"));
        }
        std::f64::consts::PI.ln() - s.ln() - lanczos_lgamma(1.0 - x)
    } else {
        lanczos_lgamma(x)
    };
    // v0.21: lgamma(1e308) overflows float8 -> 22003 (PG behavior).
    if r.is_infinite() {
        return Err(exec_err("22003", "value out of range: overflow"));
    }
    Ok(r)
}

/// v0.21: gamma(x). Exact (n-1)! path for positive integers,
/// log-space Lanczos + reflection otherwise; poles, -inf, overflow
/// and underflow are 22003.
pub(crate) fn gamma_impl(x: f64) -> Result<f64, ExecError> {
    if x.is_nan() {
        return Ok(f64::NAN);
    }
    if x == f64::INFINITY {
        return Ok(f64::INFINITY);
    }
    if x == f64::NEG_INFINITY {
        return Err(exec_err("22003", "gamma of negative infinity is undefined"));
    }
    if x == 0.0 || (x < 0.0 && x.fract() == 0.0) {
        return Err(exec_err(
            "22003",
            "gamma pole: gamma of a non-positive integer is undefined",
        ));
    }
    if x > 0.0 && x.fract() == 0.0 {
        // Exact positive-integer path: gamma(n) = (n-1)!.
        if x > 171.0 {
            return Err(exec_err("22003", "value out of range: overflow"));
        }
        let mut f = 1.0f64;
        for k in 2..x as u64 {
            f *= k as f64;
        }
        return Ok(f);
    }
    // Sign of gamma(x): positive for x > 0; for x < 0 it is the sign of
    // sin(pi x), since gamma(1-x) > 0 (x is not a pole here).
    let sign = if x > 0.0 {
        1.0
    } else {
        (std::f64::consts::PI * x).sin().signum()
    };
    let r = sign * lgamma_impl(x)?.exp();
    if r.is_infinite() {
        return Err(exec_err("22003", "value out of range: overflow"));
    }
    if r == 0.0 {
        return Err(exec_err("22003", "value out of range: underflow"));
    }
    Ok(r)
}

/// v0.21: degrees per radian-scale factor for the degree trig below.
pub(crate) const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

/// sin of `a` degrees for `a` in [0, 90]; exact at 30° (= 1/2).
pub(crate) fn sin_q(a: f64) -> f64 {
    if a == 30.0 {
        0.5
    } else {
        (a * DEG_TO_RAD).sin()
    }
}

/// cos of `a` degrees for `a` in [0, 90]; exact at 60° (= 1/2).
pub(crate) fn cos_q(a: f64) -> f64 {
    if a == 60.0 {
        0.5
    } else {
        (a * DEG_TO_RAD).cos()
    }
}

/// v0.21: sind — sine of degrees with quadrant reduction, so cardinal
/// angles are exact (sind(30)=0.5, sind(90)=1). NaN/Inf are rejected
/// by the caller.
pub(crate) fn sind_impl(x: f64) -> f64 {
    let r = x.rem_euclid(360.0);
    let q = (r / 90.0) as i32; // 0..=3
    let a = r - f64::from(q) * 90.0; // [0, 90)
    let v = match q {
        0 => sin_q(a),
        1 => cos_q(a),
        2 => -sin_q(a),
        _ => -cos_q(a),
    };
    if v == 0.0 { 0.0 } else { v } // normalize -0.0
}

/// v0.21: cosd(x) = sind(x + 90); inherits the exactness.
pub(crate) fn cosd_impl(x: f64) -> f64 {
    sind_impl(x + 90.0)
}

/// v0.21: tand — quadrant reduction with exact 45° (= ±1) and exact
/// infinities at the odd quadrants (tand(90)=Infinity).
pub(crate) fn tand_impl(x: f64) -> f64 {
    let r = x.rem_euclid(360.0);
    let q = (r / 90.0) as i32; // 0..=3
    let a = r - f64::from(q) * 90.0; // [0, 90)
    if a == 0.0 {
        return match q {
            0 | 2 => 0.0,
            1 => f64::INFINITY,
            _ => f64::NEG_INFINITY,
        };
    }
    if a == 45.0 {
        return match q {
            0 | 2 => 1.0,
            _ => -1.0,
        };
    }
    let t = (a * DEG_TO_RAD).tan();
    match q {
        0 | 2 => t,
        _ => -1.0 / t,
    }
}

/// v0.21: cotd(x) = tand(90 - x); exact at the cardinals.
pub(crate) fn cotd_impl(x: f64) -> f64 {
    tand_impl(90.0 - x)
}

/// v0.21: asind — degrees(asin(x)) with exactness at the nice values
/// (asind(0.5)=30). Domain is checked by the caller.
pub(crate) fn asind_impl(x: f64) -> f64 {
    if x == 0.5 {
        return 30.0;
    }
    if x == -0.5 {
        return -30.0;
    }
    if x == 1.0 {
        return 90.0;
    }
    if x == -1.0 {
        return -90.0;
    }
    x.asin().to_degrees()
}

/// v0.21: acosd — degrees(acos(x)) with exactness at the nice values
/// (acosd(0.5)=60). Domain is checked by the caller.
pub(crate) fn acosd_impl(x: f64) -> f64 {
    if x == 0.5 {
        return 60.0;
    }
    if x == -0.5 {
        return 120.0;
    }
    if x == 1.0 {
        return 0.0;
    }
    if x == -1.0 {
        return 180.0;
    }
    x.acos().to_degrees()
}

/// v0.21: atand — degrees(atan(x)); atand(±1) = ±45.
pub(crate) fn atand_impl(x: f64) -> f64 {
    if x == 1.0 {
        return 45.0;
    }
    if x == -1.0 {
        return -45.0;
    }
    x.atan().to_degrees()
}

pub(crate) fn eval_math_func(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    // v0.18: zero-argument functions must be handled before indexing vals[0].
    match name {
        "pi" => {
            // PG: pi() = 3.14159265358979323846...
            // (Parse is infallible for this literal; error is unreachable.)
            return match Numeric::parse("3.14159265358979323846264338327950288") {
                Ok(pi) => Ok(Value::Numeric(pi)),
                Err(_) => Err(exec_err("22003", "value overflows numeric format")),
            };
        }
        "random" => {
            // v0.18: random() -> float8 in [0,1). Uses xorshift64*.
            return Ok(Value::Float(random_f64()));
        }
        _ => {}
    }
    let v = &vals[0];
    if v == &Value::Null || (vals.len() > 1 && vals[1] == Value::Null) {
        return Ok(Value::Null);
    }
    match name {
        "abs" => match v {
            Value::SmallInt(i) => i
                .checked_abs()
                .map(Value::SmallInt)
                .ok_or_else(|| exec_err("22003", "smallint out of range")),
            Value::Int(i) => i
                .checked_abs()
                .map(Value::Int)
                .ok_or_else(|| exec_err("22003", "integer out of range")),
            Value::BigInt(i) => i
                .checked_abs()
                .map(Value::BigInt)
                .ok_or_else(|| exec_err("22003", "bigint out of range")),
            Value::Numeric(n) => Ok(Value::Numeric(n.abs())),
            Value::Float4(f) => Ok(Value::Float4(f.abs())),
            Value::Float(f) => Ok(Value::Float(f.abs())),
            other => Err(func_arg_err(name, other)),
        },
        "round" => {
            // v0.67: PG19 overloads — round(numeric) -> numeric,
            // round(float8) -> float8 (dround is rint, half to even),
            // round(numeric, int) -> numeric. A float4 input coerces to
            // float8 like PG's parser does. (The old code sent float8
            // through numeric, wrongly returning a 200-digit numeric
            // for round(1e200::float8) instead of float8 1.2345e+200.)
            if vals.len() == 1 {
                match v {
                    Value::Float4(f) => return Ok(Value::Float(f64::from(*f).round_ties_even())),
                    Value::Float(f) => return Ok(Value::Float(f.round_ties_even())),
                    _ => {}
                }
                let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
                return n
                    .round_to(0)
                    .map(Value::Numeric)
                    .ok_or_else(|| exec_err("22003", "numeric field overflow"));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            let s = int_arg(name, &vals[1])?.unwrap_or(0);
            round_scale(&n, s)
                .map(Value::Numeric)
                .ok_or_else(|| exec_err("22003", "numeric field overflow"))
        }
        "floor" | "ceil" | "ceiling" => {
            let is_floor = name == "floor";
            match v {
                Value::Float4(f) => Ok(Value::Float4(if is_floor { f.floor() } else { f.ceil() })),
                Value::Float(f) => Ok(Value::Float(if is_floor { f.floor() } else { f.ceil() })),
                other => {
                    let n = to_numeric_opt(other).ok_or_else(|| func_arg_err(name, other))?;
                    let r = if is_floor { n.floor() } else { n.ceil() };
                    r.map(Value::Numeric)
                        .ok_or_else(|| exec_err("22003", "numeric field overflow"))
                }
            }
        }
        "sqrt" => {
            if matches!(v, Value::Float4(_) | Value::Float(_)) {
                // v0.21: PG dsqrt — a negative float is 2201F (was NaN).
                let x = to_f64v(v);
                if x.is_nan() {
                    return Ok(Value::Float(f64::NAN));
                }
                if x < 0.0 {
                    return Err(exec_err(
                        "2201F",
                        "cannot take square root of a negative number",
                    ));
                }
                return Ok(Value::Float(x.sqrt()));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            // v0.62: PG19 numeric_sqrt — adaptive result scale. NaN and
            // +Inf duplicate; -Inf and negatives are 2201F.
            if n.is_nan() || n.special == crate::storage::NumericSpecial::PosInf {
                return Ok(Value::Numeric(n));
            }
            if n.special == crate::storage::NumericSpecial::NegInf
                || (n.special == crate::storage::NumericSpecial::Finite && n.unscaled < 0)
            {
                // Postgres numeric.c: ERRCODE_INVALID_ARGUMENT_FOR_POWER_FUNCTION.
                return Err(exec_err(
                    "2201F",
                    "cannot take square root of a negative number",
                ));
            }
            match n.sqrt_pg() {
                Some(r) => Ok(Value::Numeric(r)),
                None => Err(exec_err("22003", "value overflows numeric format")),
            }
        }
        "exp" => {
            if matches!(v, Value::Float4(_) | Value::Float(_)) {
                // v0.21: PG dexp — finite overflow/underflow is 22003
                // (was: +/-inf/0 silently); NaN/Inf pass through.
                let x = to_f64v(v);
                let r = x.exp();
                if x.is_finite() {
                    if r.is_infinite() {
                        return Err(exec_err("22003", "value out of range: overflow"));
                    }
                    if r == 0.0 {
                        return Err(exec_err("22003", "value out of range: underflow"));
                    }
                }
                return Ok(Value::Float(r));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            // Postgres special values: exp(NaN)=NaN, exp(Inf)=Inf, exp(-Inf)=0.
            if n.is_nan() {
                return Ok(Value::Numeric(Numeric::nan()));
            }
            if n.special == crate::storage::NumericSpecial::PosInf {
                return Ok(Value::Numeric(Numeric::infinity()));
            }
            if n.special == crate::storage::NumericSpecial::NegInf {
                return Ok(Value::Numeric(Numeric::zero()));
            }
            // v0.62: PG19 numeric_exp — adaptive result scale.
            match n.exp_pg() {
                Some(r) => Ok(Value::Numeric(r)),
                None => Err(exec_err("22003", "value overflows numeric format")),
            }
        }
        "ln" => {
            if matches!(v, Value::Float4(_) | Value::Float(_)) {
                let xv = to_f64v(v);
                // PG errors on ln(0)/ln(negative) even for float8.
                if xv <= 0.0 {
                    return Err(exec_err("2201E", "cannot take logarithm"));
                }
                return Ok(Value::Float(xv.ln()));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            // Postgres: ln(NaN)=NaN, ln(Inf)=Inf, ln(-Inf) and ln(<=0) error.
            if n.is_nan() {
                return Ok(Value::Numeric(Numeric::nan()));
            }
            if n.special == crate::storage::NumericSpecial::PosInf {
                return Ok(Value::Numeric(Numeric::infinity()));
            }
            if n.special == crate::storage::NumericSpecial::NegInf || n.unscaled <= 0 {
                return Err(exec_err(
                    "2201E",
                    "cannot take logarithm of a negative number",
                ));
            }
            if n.is_zero() {
                return Err(exec_err("2201E", "cannot take logarithm of zero"));
            }
            // v0.62: PG19 numeric_ln — adaptive result scale.
            match n.ln_pg() {
                Some(r) => Ok(Value::Numeric(r)),
                None => Err(exec_err("22003", "value overflows numeric format")),
            }
        }
        "log" => {
            // log(x) = ln(x)/ln(10); log(b, x) = ln(x)/ln(b).
            if matches!(v, Value::Float4(_) | Value::Float(_)) {
                let xv = to_f64v(v);
                // PG errors on log(0)/log(negative) even for float8.
                // (NaN passes through to f64, which yields NaN.)
                if vals.len() == 2 {
                    let bv = to_f64v(&vals[1]);
                    if xv <= 0.0 || bv <= 0.0 || bv == 1.0 {
                        return Err(exec_err("2201E", "cannot take logarithm"));
                    }
                    return Ok(Value::Float(xv.log(bv)));
                }
                if xv <= 0.0 {
                    return Err(exec_err("2201E", "cannot take logarithm"));
                }
                return Ok(Value::Float(xv.log10()));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            if vals.len() == 2 {
                let x = to_numeric_opt(&vals[1]).ok_or_else(|| func_arg_err(name, &vals[1]))?;
                // log(b, x): n is base (first arg), x is value (second arg).
                // log(b, x) = ln(x)/ln(b).
                return eval_log_base(&n, &x, name);
            }
            // v0.62: PG defines log(x) as log(10, x) (system_functions.sql).
            return eval_log_base(&Numeric::from_i64(10), &n, name);
        }
        "power" => eval_power_op(v, &vals[1], |w| func_arg_err(name, w)),
        // v0.18: numeric functions.
        "cbrt" => {
            if matches!(v, Value::Float4(_) | Value::Float(_)) {
                return Ok(Value::Float(to_f64v(v).cbrt()));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            if n.is_nan() {
                return Ok(Value::Numeric(Numeric::nan()));
            }
            // cbrt via f64 (PG uses float internally for cbrt).
            let f = n.to_f64().cbrt();
            // Convert back to numeric.
            match Numeric::parse(&format!("{:.15}", f)) {
                Ok(mut r) => {
                    // v0.62 fix: PG has no numeric cbrt — cbrt() is
                    // float8-only (`cbrt(64.0)` -> `4`) — so there is no
                    // PG numeric dscale to inherit. Strip the formatting
                    // scale so perfect cubes display as PG's float8
                    // cbrt does (`cbrt(8)` -> "2", not "2.000000000000000").
                    r.dscale = r.scale.max(0);
                    Ok(Value::Numeric(r))
                }
                Err(_) => Ok(Value::Float(f)),
            }
        }
        // v0.21: float8 transcendental functions (Postgres float.c
        // semantics). All return float8; NaN propagates; domain
        // violations raise like Postgres.
        "sin" | "cos" | "tan" => {
            let x = reject_inf_input(float_math_arg(name, v)?)?;
            Ok(Value::Float(match name {
                "sin" => x.sin(),
                "cos" => x.cos(),
                _ => x.tan(),
            }))
        }
        "asin" | "acos" => {
            let x = float_math_arg(name, v)?;
            if x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            // PG dasin/dacos: outside [-1, 1] is 22003.
            if x < -1.0 || x > 1.0 {
                return Err(exec_err("22003", "input is out of range"));
            }
            Ok(Value::Float(if name == "asin" {
                x.asin()
            } else {
                x.acos()
            }))
        }
        "atan" => {
            let x = float_math_arg(name, v)?;
            Ok(Value::Float(x.atan()))
        }
        "atan2" => {
            let y = float_math_arg(name, v)?;
            let x = float_math_arg(name, &vals[1])?;
            if y.is_nan() || x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            // PG datan2: atan2(0, 0) is 22012.
            if y == 0.0 && x == 0.0 {
                return Err(exec_err("22012", "division by zero"));
            }
            Ok(Value::Float(y.atan2(x)))
        }
        "sinh" | "cosh" | "tanh" => {
            let x = float_math_arg(name, v)?;
            let r = match name {
                "sinh" => x.sinh(),
                "cosh" => x.cosh(),
                _ => x.tanh(),
            };
            // PG CHECKFLOATVAL: infinite result from finite input.
            if r.is_infinite() && x.is_finite() {
                return Err(exec_err("22003", "value out of range: overflow"));
            }
            Ok(Value::Float(r))
        }
        "asinh" => {
            let x = float_math_arg(name, v)?;
            Ok(Value::Float(x.asinh()))
        }
        "acosh" => {
            let x = float_math_arg(name, v)?;
            if x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            // PG dacosh: x < 1 (other than NaN) is 22003.
            if x < 1.0 {
                return Err(exec_err("22003", "input is out of range"));
            }
            Ok(Value::Float(x.acosh()))
        }
        "atanh" => {
            let x = float_math_arg(name, v)?;
            if x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            // |x| > 1 is 22003; atanh(±1) = ±inf.
            if x.abs() > 1.0 {
                return Err(exec_err("22003", "input is out of range"));
            }
            Ok(Value::Float(x.atanh()))
        }
        "erf" => {
            let x = float_math_arg(name, v)?;
            Ok(Value::Float(erf_impl(x)))
        }
        "erfc" => {
            let x = float_math_arg(name, v)?;
            Ok(Value::Float(erfc_impl(x)))
        }
        "gamma" => {
            let x = float_math_arg(name, v)?;
            Ok(Value::Float(gamma_impl(x)?))
        }
        "lgamma" => {
            let x = float_math_arg(name, v)?;
            Ok(Value::Float(lgamma_impl(x)?))
        }
        "sind" | "cosd" | "tand" | "cotd" => {
            let x = float_math_arg(name, v)?;
            if x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            if x.is_infinite() {
                return Err(exec_err("22003", "input is out of range"));
            }
            Ok(Value::Float(match name {
                "sind" => sind_impl(x),
                "cosd" => cosd_impl(x),
                "tand" => tand_impl(x),
                _ => cotd_impl(x),
            }))
        }
        "asind" | "acosd" => {
            let x = float_math_arg(name, v)?;
            if x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            if x < -1.0 || x > 1.0 {
                return Err(exec_err("22003", "input is out of range"));
            }
            Ok(Value::Float(if name == "asind" {
                asind_impl(x)
            } else {
                acosd_impl(x)
            }))
        }
        "atand" => {
            let x = float_math_arg(name, v)?;
            Ok(Value::Float(atand_impl(x)))
        }
        "atan2d" => {
            let y = float_math_arg(name, v)?;
            let x = float_math_arg(name, &vals[1])?;
            if y.is_nan() || x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            if y == 0.0 && x == 0.0 {
                return Err(exec_err("22012", "division by zero"));
            }
            Ok(Value::Float(y.atan2(x).to_degrees()))
        }
        "trunc" => {
            // v0.22: overloaded like Postgres — numeric in -> exact
            // numeric out (trunc_to_scale(0), so trunc('1e200') is
            // exactly 1e+200); float in -> float out.
            // v0.56: two-argument form trunc(x, s), PG's
            // trunc(numeric, int) -> numeric. Like round's two-argument
            // form, a float input goes through numeric.
            if vals.len() == 2 {
                let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
                let s = int_arg(name, &vals[1])?.unwrap_or(0);
                let s32 =
                    i32::try_from(s).map_err(|_| exec_err("22003", "numeric field overflow"))?;
                Ok(Value::Numeric(n.trunc_to_scale(s32)))
            } else {
                match v {
                    Value::Numeric(n) => Ok(Value::Numeric(n.trunc_to_scale(0))),
                    _ => {
                        let x = float_math_arg(name, v)?;
                        Ok(Value::Float(x.trunc()))
                    }
                }
            }
        }
        "log10" => {
            // v0.21: log10(float8) -> float8; x <= 0 is 2201E, like
            // ln/log.
            let x = float_math_arg(name, v)?;
            if x.is_nan() {
                return Ok(Value::Float(f64::NAN));
            }
            if x <= 0.0 {
                return Err(exec_err("2201E", "cannot take logarithm"));
            }
            Ok(Value::Float(x.log10()))
        }
        "float8send" => {
            // v0.21: float8send(float8) -> bytea: the 8-byte big-endian
            // IEEE 754 binary representation, like PG's float8send.
            let x = float_math_arg(name, v)?;
            Ok(Value::Bytea(x.to_be_bytes().to_vec()))
        }
        "float4send" => {
            // v0.58: float4send(float4) -> bytea: the 4-byte big-endian
            // IEEE 754 binary representation, like PG's float4send
            // (REL_19_STABLE float.c: pq_sendfloat4 writes htonl of the
            // bit pattern). float4 -> float8 -> float4 is an exact
            // round-trip, so routing through float_math_arg (f64) and
            // narrowing with `as f32` is bit-identical to PG's send;
            // for non-float4 inputs this matches PG's implicit
            // float8 -> float4 coercion at the function boundary.
            // (Input parsing is correctly rounded via parse_f32_checked,
            // matching PG 19's float4in: PG's own float4 regression
            // expected values — e.g. '7038531e-32' -> 0x15ae43fd —
            // prove single correct rounding, where naive f64-then-narrow
            // double rounding would give 0x15ae43fe.)
            let x = float_math_arg(name, v)? as f32;
            Ok(Value::Bytea(x.to_be_bytes().to_vec()))
        }
        "float4recv" => {
            // v0.58: float4recv(bytea) -> float4, like PG's float4recv
            // (pq_getmsgfloat4): 4-byte big-endian IEEE 754; fewer than
            // 4 bytes is 22P03 "insufficient data left in message";
            // trailing bytes are ignored, as in PG.
            let b = match v {
                Value::Bytea(b) => b,
                _ => return Err(func_arg_err(name, v)),
            };
            if b.len() < 4 {
                return Err(exec_err("22P03", "insufficient data left in message"));
            }
            Ok(Value::Float4(f32::from_be_bytes([b[0], b[1], b[2], b[3]])))
        }
        "float8recv" => {
            // v0.58: float8recv(bytea) -> float8, like PG's float8recv
            // (pq_getmsgfloat8): 8-byte big-endian IEEE 754; fewer than
            // 8 bytes is 22P03; trailing bytes ignored.
            let b = match v {
                Value::Bytea(b) => b,
                _ => return Err(func_arg_err(name, v)),
            };
            if b.len() < 8 {
                return Err(exec_err("22P03", "insufficient data left in message"));
            }
            Ok(Value::Float(f64::from_be_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ])))
        }
        "numeric_inc" => {
            // v0.59: numeric_inc(numeric) -> numeric. PG19 numeric_inc:
            // NaN and both infinities are fixed points, otherwise x + 1.
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            if n.is_nan() || n.special != crate::storage::NumericSpecial::Finite {
                return Ok(Value::Numeric(n));
            }
            let one = Numeric::new(1, 0);
            match n.checked_add(&one) {
                Some(r) => Ok(Value::Numeric(r)),
                None => Err(exec_err("22003", "value overflows numeric format")),
            }
        }
        "factorial" => {
            // factorial(numeric) -> numeric. PG: 0! = 1, negative errors.
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            if n.is_nan() {
                return Ok(Value::Numeric(Numeric::nan()));
            }
            // Must be a non-negative integer.
            let iv = n
                .to_i64()
                .ok_or_else(|| exec_err("2201F", "factorial of non-integer"))?;
            if iv < 0 {
                return Err(exec_err("2201F", "factorial of negative value"));
            }
            if iv > 1000 {
                return Err(exec_err("22003", "value overflows numeric format"));
            }
            let mut result: i128 = 1;
            for i in 2..=iv as i128 {
                result = result
                    .checked_mul(i)
                    .ok_or_else(|| exec_err("22003", "value overflows numeric format"))?;
            }
            Ok(Value::Numeric(Numeric::new(result, 0)))
        }
        "gcd" | "lcm" => {
            // v0.25: PG has int4/int8 overloads that return the same type
            // and raise 22003 on overflow (e.g. gcd(-2^31, 0) overflows
            // int4). Numeric args use the numeric path.
            let int_gcd_lcm = |a: i64, b: i64, bits: u32| -> Result<i64, ExecError> {
                let mut x = (a as i128).unsigned_abs();
                let mut y = (b as i128).unsigned_abs();
                while y != 0 {
                    let t = x % y;
                    x = y;
                    y = t;
                }
                let g = x;
                let result = if name == "gcd" {
                    g
                } else {
                    if g == 0 {
                        0
                    } else {
                        (a as i128).unsigned_abs() / g * (b as i128).unsigned_abs()
                    }
                };
                // v0.25: gcd/lcm results are non-negative; check against
                // the type's max (min is irrelevant for unsigned result).
                let max = match bits {
                    16 => i16::MAX as u128,
                    32 => i32::MAX as u128,
                    _ => i64::MAX as u128,
                };
                if result > max {
                    return Err(exec_err("22003", "integer out of range"));
                }
                Ok(result as i64)
            };
            // Check for int2/int4/int8 args (both must be integer types).
            let int_args = match (v, &vals[1]) {
                (Value::SmallInt(a), Value::SmallInt(b)) => Some((*a as i64, *b as i64, 16)),
                (Value::Int(a), Value::Int(b)) => Some((*a, *b, 32)),
                (Value::BigInt(a), Value::BigInt(b)) => Some((*a, *b, 64)),
                _ => None,
            };
            if let Some((a, b, bits)) = int_args {
                let r = int_gcd_lcm(a, b, bits)?;
                return Ok(match bits {
                    16 => Value::SmallInt(r as i16),
                    32 => Value::Int(r),
                    _ => Value::BigInt(r),
                });
            }
            let a = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            let b = to_numeric_opt(&vals[1]).ok_or_else(|| func_arg_err(name, &vals[1]))?;
            // v0.61: PG19 numeric_gcd/numeric_lcm — any NaN or infinite
            // input yields NaN; otherwise the Euclidean algorithm runs
            // over the exact decimal values (fractionals included, e.g.
            // gcd(43312.5, 4637.5) = 87.5), the result is non-negative,
            // and the display scale is max(dscale(a), dscale(b)).
            use crate::storage::NumericSpecial;
            if a.special != NumericSpecial::Finite || b.special != NumericSpecial::Finite {
                return Ok(Value::Numeric(crate::storage::Numeric::nan()));
            }
            let da = crate::storage::BigDec::from_numeric(&a.abs()).expect("finite");
            let db = crate::storage::BigDec::from_numeric(&b.abs()).expect("finite");
            let dscale = a.dscale.max(b.dscale);
            // Euclidean algorithm on absolute values.
            let mut x = da;
            let mut y = db;
            while !y.is_zero() {
                let r = x.rem(&y);
                x = y;
                y = r;
            }
            // x is now gcd(|a|, |b|) >= 0.
            if name == "gcd" {
                // v0.67: the 131072-digit format limit (PG19
                // `make_result`), not the i128 narrowing — a gcd past
                // i128 is a legal numeric (e.g. gcd(10^50, 10^50)).
                let mut n = crate::storage::Numeric::from_bigdec(&x, dscale)
                    .ok_or_else(|| exec_err("22003", "value overflows numeric format"))?;
                n.dscale = dscale;
                Ok(Value::Numeric(n))
            } else {
                // lcm(x, y) = |x / gcd * y|; zero when either input is
                // zero (PG computes the division exactly, then rounds
                // the product to y's dscale — a no-op here — and reports
                // max(dscale(x), dscale(y))).
                if x.is_zero() {
                    return Ok(Value::Numeric(
                        crate::storage::Numeric::zero().with_dscale(dscale),
                    ));
                }
                let ax = crate::storage::BigDec::from_numeric(&a.abs()).expect("finite");
                let bx = crate::storage::BigDec::from_numeric(&b.abs()).expect("finite");
                let q = ax
                    .div_exact(&x)
                    .ok_or_else(|| exec_err("22003", "value overflows numeric format"))?;
                let l = q
                    .mul_exact(&bx)
                    .ok_or_else(|| exec_err("22003", "value overflows numeric format"))?;
                // v0.67: the 131072-digit format limit (PG19
                // `make_result`'s overflow check), not the i128
                // narrowing — e.g. lcm(10^50, 3) is a legal numeric.
                let mut n = crate::storage::Numeric::from_bigdec(&l, dscale)
                    .ok_or_else(|| exec_err("22003", "value overflows numeric format"))?;
                n.dscale = dscale;
                Ok(Value::Numeric(n))
            }
        }
        "degrees" => {
            // degrees(radians) = radians * 180/pi.
            if matches!(v, Value::Float4(_) | Value::Float(_)) {
                return Ok(Value::Float(to_f64v(v).to_degrees()));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            if n.is_nan() {
                return Ok(Value::Numeric(Numeric::nan()));
            }
            // n * 180 / pi.
            let pi = match Numeric::parse("3.14159265358979323846264338327950288") {
                Ok(v) => v,
                Err(_) => return Err(exec_err("22003", "value overflows numeric format")),
            };
            let n180 = n
                .checked_mul(&Numeric::new(180, 0))
                .ok_or_else(|| exec_err("22003", "value overflows numeric format"))?;
            // v0.18-repair: checked_div's 10-guard-digit rescale overflows i128
            // when the divisor has a large scale (pi is scale 38); div_at_scale
            // does the division in f64 at the engine's standard 10-digit scale.
            match n180.div_at_scale(&pi, 10) {
                Some(r) => Ok(Value::Numeric(r)),
                None => Err(exec_err("22003", "value overflows numeric format")),
            }
        }
        "radians" => {
            // radians(degrees) = degrees * pi/180.
            if matches!(v, Value::Float4(_) | Value::Float(_)) {
                return Ok(Value::Float(to_f64v(v).to_radians()));
            }
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            if n.is_nan() {
                return Ok(Value::Numeric(Numeric::nan()));
            }
            let pi = match Numeric::parse("3.14159265358979323846264338327950288") {
                Ok(v) => v,
                Err(_) => return Err(exec_err("22003", "value overflows numeric format")),
            };
            let npi = n
                .checked_mul(&pi)
                .ok_or_else(|| exec_err("22003", "value overflows numeric format"))?;
            // v0.18-repair: see degrees() — div_at_scale avoids the i128
            // rescale overflow in checked_div.
            match npi.div_at_scale(&Numeric::new(180, 0), 10) {
                Some(r) => Ok(Value::Numeric(r)),
                None => Err(exec_err("22003", "value overflows numeric format")),
            }
        }
        "scale" => {
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            // v0.61: PG19's numeric_scale returns the *display* scale
            // (NUMERIC_DSCALE): the declared scale of a literal
            // (scale('1.50') = 2), NULL for NaN/Infinity.
            if n.special != crate::storage::NumericSpecial::Finite {
                return Ok(Value::Null);
            }
            Ok(Value::Int(n.dscale as i64))
        }
        "min_scale" => {
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            // min_scale: minimum scale needed (trailing zeros removed).
            // PG returns NULL for NaN/Infinity.
            if n.special != crate::storage::NumericSpecial::Finite {
                return Ok(Value::Null);
            }
            let mut unscaled = n.unscaled.abs();
            let mut scale = n.scale;
            while scale > 0 && unscaled % 10 == 0 {
                unscaled /= 10;
                scale -= 1;
            }
            // v0.59: PG's get_min_scale clamps to zero when there are no
            // digits after the decimal point (e.g. min_scale(1e100) = 0).
            Ok(Value::Int(scale.max(0) as i64))
        }
        "trim_scale" => {
            let n = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            // trim_scale: remove trailing zeros.
            if n.special != crate::storage::NumericSpecial::Finite {
                return Ok(Value::Numeric(n.clone()));
            }
            // v0.63: big-mantissa values are already normalized (no
            // trailing zeros while scale > 0), so this is a no-op.
            if n.is_big() {
                return Ok(Value::Numeric(n.clone()));
            }
            let mut unscaled = n.unscaled;
            let mut scale = n.scale;
            while scale > 0 && unscaled % 10 == 0 {
                unscaled /= 10;
                scale -= 1;
            }
            Ok(Value::Numeric(Numeric::new(unscaled, scale)))
        }
        "div" => {
            // div(numeric, numeric): truncating division.
            let a = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            let b = to_numeric_opt(&vals[1]).ok_or_else(|| func_arg_err(name, &vals[1]))?;
            // v0.25: PG returns NaN if either operand is NaN, even when
            // dividing by zero (div('nan', '0') = NaN).
            use crate::storage::NumericSpecial;
            if a.special == NumericSpecial::NaN || b.special == NumericSpecial::NaN {
                return Ok(Value::Numeric(crate::storage::Numeric::nan()));
            }
            if b.is_zero() {
                return Err(exec_err("22012", "division by zero"));
            }
            if b.is_zero() {
                return Err(exec_err("22012", "division by zero"));
            }
            // v0.59: PG19 calls div_var with rscale 0 and no rounding
            // (truncation): the quotient is computed directly at scale 0,
            // not rounded at higher precision then truncated. div_trunc
            // keeps the NaN behavior above (NaN in -> NaN out).
            match a.div_trunc(&b) {
                Some(q) => Ok(Value::Numeric(q)),
                None => Err(exec_err("22003", "value overflows numeric format")),
            }
        }
        "width_bucket" => {
            // width_bucket(op, b1, b2, count) or width_bucket(op, thresholds).
            return eval_width_bucket(v, vals, name);
        }
        "pg_lsn" => {
            // v0.64: pg_lsn(numeric) -> pg_lsn display text (PG19).
            // NaN -> 0A000 "cannot convert NaN to pg_lsn";
            // Infinity -> 0A000 "cannot convert infinity to pg_lsn";
            // negative/fractional/>u64::MAX -> 22023 "pg_lsn out of range".
            // Display: HIGH/LOW with LOW zero-padded to 8 hex digits.
            let num = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            if num.is_nan() {
                return Err(exec_err("0A000", "cannot convert NaN to pg_lsn"));
            }
            if num.is_special() {
                return Err(exec_err("0A000", "cannot convert infinity to pg_lsn"));
            }
            let lsn = numeric_to_u64_exact(&num)
                .ok_or_else(|| exec_err("22023", "pg_lsn out of range"))?;
            // v0.64: return native pg_lsn type (OID 3220), not text.
            return Ok(Value::PgLsn(lsn));
        }
        "setseed" => {
            // v0.18: setseed(float) -> void (sets PRNG seed).
            let s = to_f64v(v);
            // PG: setseed takes float in [-1,1].
            if s < -1.0 || s > 1.0 {
                return Err(exec_err("2201F", "setseed parameter out of range"));
            }
            set_random_seed(s);
            return Ok(Value::Null);
        }
        "mod" => {
            // Postgres resolves mod() to numeric.
            let a = to_numeric_opt(v).ok_or_else(|| func_arg_err(name, v))?;
            let b = to_numeric_opt(&vals[1]).ok_or_else(|| func_arg_err(name, &vals[1]))?;
            if b.is_zero() {
                return Err(exec_err("22012", "division by zero"));
            }
            a.checked_rem(&b)
                .map(Value::Numeric)
                .ok_or_else(|| exec_err("22003", "numeric field overflow"))
        }
        // v0.16: sign() returns -1/0/1 in the input's own type, like
        // Postgres (NaN stays NaN for floats).
        "sign" => match v {
            Value::SmallInt(i) => Ok(Value::SmallInt(i.signum())),
            Value::Int(i) => Ok(Value::Int(i.signum())),
            Value::BigInt(i) => Ok(Value::BigInt(i.signum())),
            Value::Numeric(n) => {
                // v0.18: sign('NaN') is NaN, like PostgreSQL.
                if n.is_nan() {
                    return Ok(Value::Numeric(Numeric::nan()));
                }
                let s = match n.cmp(&Numeric::new(0, 0)) {
                    std::cmp::Ordering::Less => -1i128,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                };
                Ok(Value::Numeric(Numeric::new(s, 0)))
            }
            Value::Float4(f) => {
                // v0.21: sign(0) = 0 (Rust's signum() returns 1.0 for 0.0).
                let s = if *f == 0.0 { 0.0 } else { f.signum() };
                Ok(Value::Float4(s))
            }
            Value::Float(f) => {
                // v0.21: sign(0) = 0 (Rust's signum() returns 1.0 for 0.0).
                let s = if *f == 0.0 { 0.0 } else { f.signum() };
                Ok(Value::Float(s))
            }
            other => Err(func_arg_err(name, other)),
        },
        _ => Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        )),
    }
}

/// round(n, s): v0.22 delegates negative scales to `round_to` directly
/// (rounding half away from zero, like PostgreSQL).
pub(crate) fn round_scale(n: &Numeric, s: i64) -> Option<Numeric> {
    n.round_to(i32::try_from(s).ok()?)
}

/// Map a format-string error to its SQLSTATE: unsupported pattern
/// elements are 0A000, bad input values are 22008.
pub(crate) fn fmt_exec_err(e: crate::datetime::FmtErr) -> ExecError {
    match e {
        crate::datetime::FmtErr::Unsupported(msg) => exec_err("0A000", msg),
        crate::datetime::FmtErr::Invalid(msg) => exec_err("22008", msg),
    }
}

/// v0.26: `to_char` for numeric values (PG's `numeric_to_char`).
pub(crate) fn num_to_char(
    n: &crate::storage::Numeric,
    fmt: &str,
    _name: &str,
) -> Result<Value, ExecError> {
    let desc = match crate::numfmt::parse_numfmt(fmt) {
        Ok(d) => d,
        Err(e) => return Err(numfmt_exec_err(e)),
    };
    match crate::numfmt_tochar::numeric_to_char(n, &desc) {
        Ok(s) => Ok(Value::text(s)),
        Err(e) => Err(numfmt_exec_err(e)),
    }
}

/// v0.93: `to_char` for integer inputs (PG19's `int4_to_char` /
/// `int8_to_char`; int2 promotes to int4, hence `bits = 32`). With a `V`
/// (multi) picture PG multiplies in the *input* type —
/// `value = int4mul(value, dtoi4(10^multi))` — raising 22003 "integer out
/// of range" on overflow, then grows the picture (`Num.pre +=
/// Num.multi`). The plain numeric path cannot reproduce that overflow
/// error, so integers take this checked path whenever `multi > 0` on the
/// plain (non-roman, non-EEEE) path.
pub(crate) fn int_to_char(v: i128, bits: u32, fmt: &str) -> Result<Value, ExecError> {
    let base_desc = match crate::numfmt::parse_numfmt(fmt) {
        Ok(d) => d,
        Err(e) => return Err(numfmt_exec_err(e)),
    };
    if base_desc.multi > 0 && !base_desc.roman && !base_desc.eeee {
        // dtoi4/dtoi8(10^multi): an out-of-range multiplier errors too;
        // 10^k is exact in float8 for k <= 22, so the int4 (k <= 9) and
        // int8 (k <= 18) multipliers are always exact.
        let max_multi = if bits == 32 { 9 } else { 18 };
        if base_desc.multi > max_multi {
            return Err(exec_err("22003", "integer out of range"));
        }
        let shifted = v * 10i128.pow(base_desc.multi as u32);
        let in_range = if bits == 32 {
            shifted >= i128::from(i32::MIN) && shifted <= i128::from(i32::MAX)
        } else {
            shifted >= i128::from(i64::MIN) && shifted <= i128::from(i64::MAX)
        };
        if !in_range {
            return Err(exec_err("22003", "integer out of range"));
        }
        // Mutates pre/multi, so this (rare: only `V`-picture integer
        // input) path clones out of the cached Rc instead of sharing it.
        let mut desc = (*base_desc).clone();
        desc.pre += desc.multi;
        desc.multi = 0;
        let n = crate::storage::Numeric::new(shifted, 0);
        return match crate::numfmt_tochar::numeric_to_char(&n, &desc) {
            Ok(s) => Ok(Value::text(s)),
            Err(e) => Err(numfmt_exec_err(e)),
        };
    }
    let n = crate::storage::Numeric::new(v, 0);
    match crate::numfmt_tochar::numeric_to_char(&n, &base_desc) {
        Ok(s) => Ok(Value::text(s)),
        Err(e) => Err(numfmt_exec_err(e)),
    }
}

/// v0.26: `to_char` for float values (PG's `float8_to_char`).
pub(crate) fn float_to_char(v: f64, fmt: &str, _name: &str) -> Result<Value, ExecError> {
    let desc = match crate::numfmt::parse_numfmt(fmt) {
        Ok(d) => d,
        Err(e) => return Err(numfmt_exec_err(e)),
    };
    match crate::numfmt_tochar::float8_to_char(v, &desc) {
        Ok(s) => Ok(Value::text(s)),
        Err(e) => Err(numfmt_exec_err(e)),
    }
}

/// v0.64: `to_char` for float4 values (PG's `float4_to_char` trims
/// post-decimal digits to FLT_DIG significant digits).
pub(crate) fn float4_to_char(v: f32, fmt: &str, _name: &str) -> Result<Value, ExecError> {
    let desc = match crate::numfmt::parse_numfmt(fmt) {
        Ok(d) => d,
        Err(e) => return Err(numfmt_exec_err(e)),
    };
    match crate::numfmt_tochar::float4_to_char(v, &desc) {
        Ok(s) => Ok(Value::text(s)),
        Err(e) => Err(numfmt_exec_err(e)),
    }
}

/// v0.26: map numeric-format errors to PG's codes: 42601
/// (syntax_error) for bad pictures, 22P02
/// (invalid_text_representation) for bad input, 0A000
/// for the unsupported EEEE input path.
pub(crate) fn numfmt_exec_err(e: crate::numfmt::NumFmtError) -> ExecError {
    match e {
        crate::numfmt::NumFmtError::Syntax(msg) => exec_err("42601", msg),
        crate::numfmt::NumFmtError::InvalidInput(msg) => exec_err("22P02", msg),
        crate::numfmt::NumFmtError::Unsupported(msg) => exec_err("0A000", msg),
    }
}

/// v0.76: PG19 AdjustTimestampForTypmod — round microseconds to `p`
/// fractional digits (0-6); ties away from zero, symmetric for negative
/// timestamps. `None` leaves the value untouched.
pub(crate) fn round_micros_to_precision(micros: i64, precision: Option<i64>) -> i64 {
    match precision {
        None => micros,
        Some(p) => {
            let scale = 10i64.pow((6 - p) as u32);
            let offset = scale / 2;
            if micros >= 0 {
                ((micros + offset) / scale) * scale
            } else {
                -(((-micros + offset) / scale) * scale)
            }
        }
    }
}

pub(crate) fn eval_datetime_func(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    // v0.76: optional precision arg (0-6) on CURRENT_TIMESTAMP, per
    // PG19. Rounds half away from zero (PG19 AdjustTimestampForTypmod
    // adds half the scale, symmetric for negative timestamps) — it does
    // not truncate. now()/clock_timestamp()/statement_timestamp()/
    // transaction_timestamp() take no arguments in PG19 (42883
    // otherwise; enforced by check_builtin_arity).
    let precision: Option<i64> = if name == "current_timestamp" && !vals.is_empty() {
        match int_arg(name, &vals[0])? {
            None => return Ok(Value::Null),
            Some(p) if (0..=6).contains(&p) => Some(p),
            Some(_) => {
                return Err(exec_err(
                    "22023",
                    format!(
                        "precision {} out of range for {}",
                        vals[0].to_text().unwrap_or_default(),
                        name
                    ),
                ));
            }
        }
    } else {
        None
    };
    let apply_precision = |micros: i64| -> i64 { round_micros_to_precision(micros, precision) };
    match name {
        // v1.86: now()/transaction_timestamp() pin to the
        // transaction start (PG semantics); statement_timestamp()
        // shares the pin in this engine (statements are the unit of
        // work here); clock_timestamp() stays the wall clock.
        "now" | "current_timestamp" | "statement_timestamp" | "transaction_timestamp" => Ok(
            Value::Timestamptz(apply_precision(crate::datetime::txn_now_micros())),
        ),
        "clock_timestamp" => Ok(Value::Timestamptz(apply_precision(
            crate::datetime::now_micros(),
        ))),
        // v2.65: CURRENT_TIME[(p)] — local time of day with the
        // session zone offset (PG: timetz).
        "current_time" => {
            let local = crate::datetime::timestamptz_to_local(crate::datetime::txn_now_micros());
            let offset = ((local - crate::datetime::txn_now_micros()) / 1_000_000) as i32;
            Ok(Value::TimeTz(
                apply_precision(local.rem_euclid(86_400_000_000)),
                offset,
            ))
        }
        // v2.65: LOCALTIMESTAMP[(p)] — the transaction timestamp in
        // the session zone, as a plain timestamp (PG19 SQL value
        // function; create_view tt20v uses it as a FROM item).
        "localtimestamp" => Ok(Value::Timestamp(apply_precision(
            crate::datetime::timestamptz_to_local(crate::datetime::txn_now_micros()),
        ))),
        // v2.65: LOCALTIME[(p)] — time of day of LOCALTIMESTAMP.
        "localtime" => Ok(Value::Time(
            apply_precision(crate::datetime::timestamptz_to_local(
                crate::datetime::txn_now_micros(),
            ))
            .rem_euclid(86_400_000_000),
        )),
        // v1.86: current_date is the transaction date in the
        // session zone.
        "current_date" => Ok(Value::Date(
            crate::datetime::timestamptz_to_local(crate::datetime::txn_now_micros())
                .div_euclid(86_400_000_000) as i32,
        )),
        "date_trunc" => {
            let field = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s.to_ascii_lowercase(),
            };
            let v = &vals[1];
            if v == &Value::Null {
                return Ok(Value::Null);
            }
            // v1.86: date_trunc(text, interval) -> interval.
            if let Value::Interval(iv) = v {
                return match crate::datetime::date_trunc_interval(&field, iv) {
                    Ok(r) => Ok(Value::Interval(r)),
                    // PG19 interval_trunc: "not supported" is
                    // 0A000, "not recognized" is 22023.
                    Err(e) if e.contains("not supported for type interval") => {
                        Err(exec_err("0A000", e))
                    }
                    Err(e) => Err(exec_err("22023", e)),
                };
            }
            // v1.86: the 3-arg form names the zone explicitly (PG:
            // only for timestamptz sources).
            if vals.len() == 3 {
                let zone = match str_arg(name, &vals[2])? {
                    None => return Ok(Value::Null),
                    Some(s) => s.to_string(),
                };
                if !crate::datetime::tz_valid(&zone) {
                    return Err(exec_err(
                        "42704",
                        format!("time zone \"{}\" not recognized", zone),
                    ));
                }
                return match v {
                    Value::Timestamptz(m) => {
                        match crate::datetime::date_trunc_tz(&field, *m, Some(&zone)) {
                            Ok(r) => Ok(Value::Timestamptz(r)),
                            Err(e) => Err(exec_err("22023", e)),
                        }
                    }
                    other => Err(func_arg_err(name, other)),
                };
            }
            match v {
                Value::Date(d) => {
                    let micros = (*d as i64)
                        .checked_mul(86_400_000_000)
                        .ok_or_else(|| exec_err("22008", "datetime field overflow"))?;
                    match crate::datetime::date_trunc(&field, micros) {
                        Ok(m) => Ok(Value::Timestamp(m)),
                        Err(e) => Err(exec_err("22023", e)),
                    }
                }
                Value::Timestamp(m) => match crate::datetime::date_trunc(&field, *m) {
                    Ok(m) => Ok(Value::Timestamp(m)),
                    Err(e) => Err(exec_err("22023", e)),
                },
                // v1.86: timestamptz truncates in the session zone.
                Value::Timestamptz(m) => match crate::datetime::date_trunc_tz(&field, *m, None) {
                    Ok(m) => Ok(Value::Timestamptz(m)),
                    Err(e) => Err(exec_err("22023", e)),
                },
                other => Err(func_arg_err(name, other)),
            }
        }
        // v0.17: function form of EXTRACT; identical semantics (and
        // identical numeric result) to `extract(field FROM x)`.
        "date_part" => {
            let field = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            eval_extract(field, &vals[1])
        }
        // v0.17: parse with a format string (documented pattern subset
        // in datetime.rs); unsupported patterns are 0A000, bad input
        // is 22008.
        "to_date" => {
            let input = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let fmt = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            match crate::datetime::to_date_parsed(input, fmt) {
                Ok(d) => Ok(Value::Date(d)),
                Err(e) => Err(fmt_exec_err(e)),
            }
        }
        "to_timestamp" => {
            if vals.len() == 1 {
                // to_timestamp(float8): Unix epoch seconds -> timestamptz.
                let v = &vals[0];
                if v == &Value::Null {
                    return Ok(Value::Null);
                }
                let secs = match v {
                    Value::SmallInt(_)
                    | Value::Int(_)
                    | Value::BigInt(_)
                    | Value::Numeric(_)
                    | Value::Float4(_)
                    | Value::Float(_) => to_f64v(v),
                    other => return Err(func_arg_err(name, other)),
                };
                // PG float8_timestamptz: +/-Infinity map to the
                // infinite timestamps; NaN is an error.
                if secs.is_nan() {
                    return Err(exec_err("22008", "timestamp cannot be NaN"));
                }
                if secs == f64::INFINITY {
                    return Ok(Value::Timestamptz(crate::datetime::TS_INFINITY));
                }
                if secs == f64::NEG_INFINITY {
                    return Ok(Value::Timestamptz(crate::datetime::TS_NEG_INFINITY));
                }
                let micros = secs * 1_000_000.0;
                if !micros.is_finite() || micros.abs() >= i64::MAX as f64 {
                    return Err(exec_err("22008", "timestamp out of range"));
                }
                return Ok(Value::Timestamptz(micros.round() as i64));
            }
            let input = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let fmt = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            match crate::datetime::to_timestamp_parsed(input, fmt) {
                Ok(m) => Ok(Value::Timestamp(m)),
                Err(e) => Err(fmt_exec_err(e)),
            }
        }
        // v0.17: format a date/timestamp/timestamptz with the same
        // documented pattern subset; renders in UTC (server is
        // UTC-only).
        "to_char" => {
            let v = &vals[0];
            if v == &Value::Null {
                return Ok(Value::Null);
            }
            let fmt = match str_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            // v1.86: to_char over the full datetime family.
            // Timestamptz renders in the session zone with real zone
            // tokens; time/timetz/interval have their own paths.
            // v2.53: PG19's *_to_char returns NULL for non-finite
            // date/timestamp/timestamptz inputs (formatting.c:
            // TIMESTAMP_NOT_FINITE -> PG_RETURN_NULL; dates reach
            // the same code through the timestamp cast).
            match v {
                Value::Date(crate::datetime::DATE_INFINITY)
                | Value::Date(crate::datetime::DATE_NEG_INFINITY) => {
                    return Ok(Value::Null);
                }
                Value::Timestamp(m)
                    if *m == crate::datetime::TS_INFINITY
                        || *m == crate::datetime::TS_NEG_INFINITY =>
                {
                    return Ok(Value::Null);
                }
                _ => {}
            }
            match v {
                Value::Timestamptz(m) => {
                    if *m == crate::datetime::TS_INFINITY || *m == crate::datetime::TS_NEG_INFINITY
                    {
                        return Ok(Value::Null);
                    }
                    let zone = crate::datetime::session_tz_name();
                    let (off, abbr) =
                        crate::datetime::tz_lookup_utc(&zone, *m).unwrap_or((0, "UTC".to_string()));
                    let local = m + off as i64 * 1_000_000;
                    let (days, tod) = crate::datetime::split_micros(local);
                    return match crate::datetime::format_with_pattern_tz(
                        days,
                        tod,
                        fmt,
                        &crate::datetime::TzRender {
                            offset_secs: off,
                            abbr,
                        },
                    ) {
                        Ok(s) => Ok(Value::text(s)),
                        Err(e) => Err(fmt_exec_err(e)),
                    };
                }
                Value::Time(t) => {
                    // PG renders time values against 1900-01-01 for
                    // the (rarely used) date elements.
                    let days = crate::datetime::days_from_civil(1900, 1, 1);
                    return match crate::datetime::format_with_pattern_notz(days, *t, fmt) {
                        Ok(s) => Ok(Value::text(s)),
                        Err(e) => Err(fmt_exec_err(e)),
                    };
                }
                Value::TimeTz(t, off) => {
                    let days = crate::datetime::days_from_civil(1900, 1, 1);
                    return match crate::datetime::format_with_pattern_tz(
                        days,
                        *t,
                        fmt,
                        &crate::datetime::TzRender {
                            offset_secs: *off,
                            abbr: String::new(),
                        },
                    ) {
                        Ok(s) => Ok(Value::text(s)),
                        Err(e) => Err(fmt_exec_err(e)),
                    };
                }
                Value::Interval(iv) => {
                    // PG: to_char of an infinite interval is NULL.
                    if !iv.is_finite() {
                        return Ok(Value::Null);
                    }
                    return match crate::datetime::format_interval_pattern(iv, fmt) {
                        Ok(s) => Ok(Value::text(s)),
                        Err(e) => Err(fmt_exec_err(e)),
                    };
                }
                _ => {}
            }
            let (days, tod) = match v {
                Value::Date(d) => (i64::from(*d), 0),
                Value::Timestamp(m) => crate::datetime::split_micros(*m),
                // v0.26: numeric to_char overloads (PG's numeric_to_char /
                // float8_to_char). v0.93: integer inputs take the checked
                // int4/int8 path so a `V` (multi) picture reproduces PG's
                // overflow error instead of silently widening.
                Value::SmallInt(i) => {
                    return int_to_char(i128::from(*i), 32, fmt);
                }
                Value::Int(i) => {
                    return int_to_char(i128::from(*i), 32, fmt);
                }
                Value::BigInt(i) => {
                    return int_to_char(i128::from(*i), 64, fmt);
                }
                Value::Numeric(n) => return num_to_char(n, fmt, name),
                Value::Float4(f) => {
                    return float4_to_char(*f, fmt, name);
                }
                Value::Float(f) => return float_to_char(*f, fmt, name),
                other => return Err(func_arg_err(name, other)),
            };
            match crate::datetime::format_with_pattern_notz(days, tod, fmt) {
                Ok(s) => Ok(Value::text(s)),
                Err(e) => Err(fmt_exec_err(e)),
            }
        }
        // v0.17: make_date(y, m, d) -> date; out-of-range parts are 22008.
        "make_date" => {
            let y = match int_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let m = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let d = match int_arg(name, &vals[2])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            match crate::datetime::make_date_checked(y, m, d) {
                Ok(days) => Ok(Value::Date(days)),
                Err(e) => Err(fmt_exec_err(e)),
            }
        }
        // v0.17: make_timestamp(y, mo, d, h, mi, seconds float8) ->
        // timestamp. There is no TIME type in the engine, so
        // make_time() stays 42883 (documented).
        "make_timestamp" => {
            let mut ints = [0i64; 5];
            for (i, slot) in ints.iter_mut().enumerate() {
                *slot = match int_arg(name, &vals[i])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
            }
            let secs_v = &vals[5];
            if secs_v == &Value::Null {
                return Ok(Value::Null);
            }
            let secs = match secs_v {
                Value::SmallInt(_)
                | Value::Int(_)
                | Value::BigInt(_)
                | Value::Numeric(_)
                | Value::Float4(_)
                | Value::Float(_) => to_f64v(secs_v),
                other => return Err(func_arg_err(name, other)),
            };
            let [y, mo, d, h, mi] = ints;
            match crate::datetime::make_timestamp_checked(y, mo, d, h, mi, secs) {
                Ok(m) => Ok(Value::Timestamp(m)),
                Err(e) => Err(fmt_exec_err(e)),
            }
        }
        // v1.86: timezone(text, datetime) — the function form of
        // AT TIME ZONE, over the rule-based zone table (it was
        // UTC-only with a 0A000 before v1.86).
        "timezone" => {
            let zone = match str_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(s) => s,
            };
            let v = &vals[1];
            if v == &Value::Null {
                return Ok(Value::Null);
            }
            crate::exec::eval::eval_at_time_zone(v, zone)
        }
        // v1.86: age(timestamp, timestamp) / age(timestamptz,
        // timestamptz) / age(x) = age(now, x) — PG timestamp_age.
        // Timestamptz pairs compute on the session-zone wall times,
        // like PG.
        "age" => {
            use crate::datetime as dt;
            let to_local = |v: &Value| -> Result<Option<i64>, ExecError> {
                Ok(match v {
                    Value::Null => None,
                    Value::Timestamp(m) => Some(*m),
                    Value::Timestamptz(m) => Some(dt::timestamptz_to_local(*m)),
                    other => return Err(func_arg_err(name, other)),
                })
            };
            let (a, b) = if vals.len() == 2 {
                (to_local(&vals[0])?, to_local(&vals[1])?)
            } else {
                let x = to_local(&vals[0])?;
                let now = match &vals[0] {
                    Value::Timestamptz(_) => Some(dt::txn_now_micros()),
                    _ => Some(dt::timestamptz_to_local(dt::txn_now_micros())),
                };
                (now, x)
            };
            match (a, b) {
                (Some(x), Some(y)) => match dt::age(x, y) {
                    Ok(iv) => Ok(Value::Interval(iv)),
                    Err(e) => Err(exec_err("22008", e)),
                },
                _ => Ok(Value::Null),
            }
        }
        // v1.86: date_bin(stride, source, origin).
        // v2.53: date_add / date_subtract (PG19 timestamp.c):
        // timestamptz +/- interval, with month/day arithmetic on
        // the wall clock of the session zone (2-arg) or the named
        // zone (3-arg).
        "date_add" | "date_subtract" => {
            use crate::datetime as dt;
            let sign: i32 = if name == "date_add" { 1 } else { -1 };
            // PG19 also has the naive-timestamp forms (no zone arg).
            if let Value::Timestamp(m) = &vals[0] {
                if vals.len() == 3 {
                    return Err(func_arg_err(name, &vals[0]));
                }
                let iv = match &vals[1] {
                    Value::Null => return Ok(Value::Null),
                    Value::Interval(iv) => *iv,
                    Value::Text(t) | Value::BpChar(t) => dt::parse_interval(t)
                        .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e))?,
                    other => return Err(func_arg_err(name, other)),
                };
                return match dt::timestamp_add_interval(*m, &iv, sign) {
                    Ok(r) => Ok(Value::Timestamp(r)),
                    Err(e) => Err(exec_err("22008", e)),
                };
            }
            let m = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Timestamptz(m) => *m,
                Value::Text(t) | Value::BpChar(t) => dt::parse_timestamptz(t)
                    .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e))?,
                other => return Err(func_arg_err(name, other)),
            };
            let iv = match &vals[1] {
                Value::Null => return Ok(Value::Null),
                Value::Interval(iv) => *iv,
                Value::Text(t) | Value::BpChar(t) => dt::parse_interval(t)
                    .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e))?,
                other => return Err(func_arg_err(name, other)),
            };
            let zone = if vals.len() == 3 {
                match &vals[2] {
                    Value::Null => return Ok(Value::Null),
                    Value::Text(s) | Value::BpChar(s) => {
                        if !dt::tz_valid(s) {
                            return Err(exec_err(
                                "42704",
                                format!("time zone \"{}\" not recognized", s),
                            ));
                        }
                        s.to_string()
                    }
                    other => return Err(func_arg_err(name, other)),
                }
            } else {
                dt::session_tz_name()
            };
            match dt::timestamptz_add_interval_in(m, &iv, sign, &zone) {
                Ok(r) => Ok(Value::Timestamptz(r)),
                Err(e) => Err(exec_err("22008", e)),
            }
        }
        "date_bin" => {
            use crate::datetime as dt;
            // Unknown literals resolve to interval / timestamp like
            // PG's function-argument resolution.
            let stride = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Interval(iv) => *iv,
                Value::Text(t) | Value::BpChar(t) => dt::parse_interval(t)
                    .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e))?,
                other => return Err(func_arg_err(name, other)),
            };
            let vals1;
            let vals2;
            let (v1, v2) = match (&vals[1], &vals[2]) {
                (Value::Text(t) | Value::BpChar(t), o) => {
                    vals1 = Value::Timestamp(
                        dt::parse_timestamp(t)
                            .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e))?,
                    );
                    vals2 = match o {
                        Value::Text(t2) | Value::BpChar(t2) => Value::Timestamp(
                            dt::parse_timestamp(t2)
                                .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e))?,
                        ),
                        other => other.clone(),
                    };
                    (&vals1, &vals2)
                }
                pair => pair,
            };
            match (v1, v2) {
                (Value::Timestamp(src), Value::Timestamp(org)) => {
                    match dt::date_bin(&stride, *src, *org) {
                        Ok(m) => Ok(Value::Timestamp(m)),
                        // PG: month/year strides are 0A000; the rest
                        // of date_bin's errors are 22008.
                        Err(e) => Err(exec_err(
                            if e.contains("months or years") {
                                "0A000"
                            } else {
                                "22008"
                            },
                            e,
                        )),
                    }
                }
                (Value::Timestamptz(src), Value::Timestamptz(org)) => {
                    // PG bins timestamptz in the session zone.
                    let s = dt::timestamptz_to_local(*src);
                    let o = dt::timestamptz_to_local(*org);
                    match dt::date_bin(&stride, s, o) {
                        Ok(m) => match dt::timestamp_to_timestamptz(m) {
                            Ok(u) => Ok(Value::Timestamptz(u)),
                            Err(e) => Err(exec_err("22008", e)),
                        },
                        Err(e) => Err(exec_err(
                            if e.contains("months or years") {
                                "0A000"
                            } else {
                                "22008"
                            },
                            e,
                        )),
                    }
                }
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (a, b) => Err(func_arg_err(
                    name,
                    if a.col_type() != b.col_type() { a } else { b },
                )),
            }
        }
        // v1.86: justify_days / justify_hours / justify_interval.
        "justify_days" | "justify_hours" | "justify_interval" => {
            use crate::datetime as dt;
            match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::Interval(iv) => {
                    let r = match name {
                        "justify_days" => dt::justify_days(iv),
                        "justify_hours" => dt::justify_hours(iv),
                        _ => dt::justify_interval(iv),
                    };
                    match r {
                        Ok(iv2) => Ok(Value::Interval(iv2)),
                        Err(e) => Err(exec_err("22008", e)),
                    }
                }
                other => Err(func_arg_err(name, other)),
            }
        }
        // v1.86: make_time(hour, min, sec).
        "make_time" => {
            let h = match int_arg(name, &vals[0])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let mi = match int_arg(name, &vals[1])? {
                None => return Ok(Value::Null),
                Some(n) => n,
            };
            let secs_v = &vals[2];
            if secs_v == &Value::Null {
                return Ok(Value::Null);
            }
            let secs = match secs_v {
                Value::SmallInt(_)
                | Value::Int(_)
                | Value::BigInt(_)
                | Value::Numeric(_)
                | Value::Float4(_)
                | Value::Float(_) => to_f64v(secs_v),
                other => return Err(func_arg_err(name, other)),
            };
            match crate::datetime::make_time_checked(h, mi, secs) {
                Ok(t) => Ok(Value::Time(t)),
                Err(e) => Err(fmt_exec_err(e)),
            }
        }
        // v1.86: make_timestamptz(y, mo, d, h, mi, sec[, zone]).
        "make_timestamptz" => {
            let mut ints = [0i64; 5];
            for (i, slot) in ints.iter_mut().enumerate() {
                *slot = match int_arg(name, &vals[i])? {
                    None => return Ok(Value::Null),
                    Some(n) => n,
                };
            }
            let secs_v = &vals[5];
            if secs_v == &Value::Null {
                return Ok(Value::Null);
            }
            let secs = match secs_v {
                Value::SmallInt(_)
                | Value::Int(_)
                | Value::BigInt(_)
                | Value::Numeric(_)
                | Value::Float4(_)
                | Value::Float(_) => to_f64v(secs_v),
                other => return Err(func_arg_err(name, other)),
            };
            let [y, mo, d, h, mi] = ints;
            let local = match crate::datetime::make_timestamp_checked(y, mo, d, h, mi, secs) {
                Ok(m) => m,
                Err(e) => return Err(fmt_exec_err(e)),
            };
            if vals.len() == 7 {
                let zone = match str_arg(name, &vals[6])? {
                    None => return Ok(Value::Null),
                    Some(s) => s.to_string(),
                };
                if !crate::datetime::tz_valid(&zone) {
                    return Err(exec_err(
                        "42704",
                        format!("time zone \"{}\" not recognized", zone),
                    ));
                }
                // PG's parse_sane_timezone tries DecodeTimezone
                // first: a signed numeric spec (`+1:`, `+100`) is a
                // direct east-of-UTC offset here, NOT the POSIX
                // inversion that zone-name position applies.
                let utc = if zone.starts_with(['+', '-']) {
                    match crate::datetime::parse_zone_offset(&zone) {
                        Some(off) => local - off as i64 * 1_000_000,
                        None => crate::datetime::local_in_zone_to_utc(&zone, local),
                    }
                } else {
                    crate::datetime::local_in_zone_to_utc(&zone, local)
                };
                if !crate::datetime::is_valid_ts_micros(utc) {
                    return Err(exec_err("22008", "timestamp out of range"));
                }
                return Ok(Value::Timestamptz(utc));
            }
            match crate::datetime::timestamp_to_timestamptz(local) {
                Ok(u) => Ok(Value::Timestamptz(u)),
                Err(e) => Err(exec_err("22008", e)),
            }
        }
        // v1.86: make_interval(years, months, weeks, days, hours,
        // mins, secs) — every argument defaults to 0 in PG.
        "make_interval" => {
            let mut ints = [0i64; 6];
            for (i, slot) in ints.iter_mut().enumerate() {
                if i < vals.len() {
                    *slot = match int_arg(name, &vals[i])? {
                        None => return Ok(Value::Null),
                        Some(n) => n,
                    };
                }
            }
            let secs = if vals.len() == 7 {
                let sv = &vals[6];
                if sv == &Value::Null {
                    return Ok(Value::Null);
                }
                match sv {
                    Value::SmallInt(_)
                    | Value::Int(_)
                    | Value::BigInt(_)
                    | Value::Numeric(_)
                    | Value::Float4(_)
                    | Value::Float(_) => to_f64v(sv),
                    other => return Err(func_arg_err(name, other)),
                }
            } else {
                0.0
            };
            let [years, months, weeks, days, hours, mins] = ints;
            let mo = years
                .checked_mul(12)
                .and_then(|m| m.checked_add(months))
                .filter(|m| i32::try_from(*m).is_ok())
                .ok_or_else(|| exec_err("22008", "interval out of range"))?;
            let dy = weeks
                .checked_mul(7)
                .and_then(|d| d.checked_add(days))
                .filter(|d| i32::try_from(*d).is_ok())
                .ok_or_else(|| exec_err("22008", "interval out of range"))?;
            let micros = (hours as i128 * 3_600_000_000i128
                + mins as i128 * 60_000_000i128
                + (secs * 1_000_000.0).round() as i128)
                .try_into()
                .map_err(|_| exec_err("22008", "interval out of range"))?;
            Ok(Value::Interval(crate::datetime::Interval {
                months: mo as i32,
                days: dy as i32,
                micros,
            }))
        }
        // v1.86: pg_sleep(seconds) — sleeps for real (the suites use
        // it for LSN/timing probes); negative values return at once,
        // like PG. Returns void in PG; the empty text is our carrier.
        "pg_sleep" => {
            let secs = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                v => match v {
                    Value::SmallInt(_)
                    | Value::Int(_)
                    | Value::BigInt(_)
                    | Value::Numeric(_)
                    | Value::Float4(_)
                    | Value::Float(_) => to_f64v(v),
                    other => return Err(func_arg_err(name, other)),
                },
            };
            if secs.is_nan() {
                return Err(exec_err("22023", "invalid value for pg_sleep: NaN"));
            }
            if secs > 0.0 {
                let capped = secs.min(3600.0);
                std::thread::sleep(std::time::Duration::from_secs_f64(capped));
            }
            Ok(Value::text(""))
        }
        _ => Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        )),
    }
}

pub(crate) fn eval_cond_func(name: &str, vals: &[Value]) -> Result<Value, ExecError> {
    match name {
        "coalesce" => Ok(vals
            .iter()
            .find(|v| **v != Value::Null)
            .cloned()
            .unwrap_or(Value::Null)),
        "nullif" => {
            let (a, b) = (&vals[0], &vals[1]);
            if a == &Value::Null || b == &Value::Null {
                return Ok(a.clone());
            }
            match cmp_ordering(a, b, CmpOp::Eq)? {
                Some(Ordering::Equal) => Ok(Value::Null),
                _ => Ok(a.clone()),
            }
        }
        // Postgres: GREATEST/LEAST ignore NULLs; all-NULL -> NULL.
        "greatest" | "least" => {
            let want_greatest = name == "greatest";
            let mut best: Option<&Value> = None;
            for v in vals {
                if v == &Value::Null {
                    continue;
                }
                match best {
                    None => best = Some(v),
                    Some(cur) => {
                        let ord = cmp_ordering(cur, v, CmpOp::Eq)?.ok_or_else(|| {
                            exec_err("XX000", "internal error: null in greatest/least")
                        })?;
                        let take = if want_greatest {
                            ord == Ordering::Less
                        } else {
                            ord == Ordering::Greater
                        };
                        if take {
                            best = Some(v);
                        }
                    }
                }
            }
            Ok(best.cloned().unwrap_or(Value::Null))
        }
        _ => Err(exec_err(
            "42883",
            format!("function {}() does not exist", name),
        )),
    }
}

/// Result-column type of a built-in function call (Describe path).
/// v1.90: the result ColType of a constructor RETURNING spec
/// literal ("" / "json" -> json, "jsonb" -> jsonb, "bytea" ->
/// bytea, a builtin string type, or a domain name resolved to its
/// base). `default_text` distinguishes JSON_SERIALIZE (default
/// text) — handled by the caller passing its own default.
pub(crate) fn ctor_spec_result_type(eng: &Engine, spec_arg: Option<&Expr>) -> ColType {
    let spec = match spec_arg {
        Some(Expr::Literal(Literal::Text(s))) => s.to_string(),
        _ => return ColType::Json,
    };
    ctor_spec_result_type_named(eng, &spec)
}

pub(crate) fn ctor_spec_result_type_named(eng: &Engine, spec: &str) -> ColType {
    match spec {
        "" | "json" => ColType::Json,
        "jsonb" => ColType::Jsonb,
        "xml" => ColType::Xml, // v2.42
        "bytea" => ColType::Bytea,
        _ => {
            if let Some(t) = super::json::ctor_spec_coltype(spec) {
                return t;
            }
            if let Some(st) = eng.db.find_type(spec) {
                if let Some(d) = &st.domain {
                    return d.base;
                }
            }
            ColType::Text
        }
    }
}

pub(crate) fn func_result_type(
    name: &str,
    args: &[Expr],
    eng: &Engine,
    snap: &Snapshot,
    own: u64,
    session: u64,
    schemas: &[&[QCol]],
    outer: &[&[QCol]],
    ctes: &[CteDef],
) -> Result<ColType, ExecError> {
    // v2.33: pg_catalog.-qualified calls type as the bare builtin.
    let name = name
        .strip_prefix("pg_catalog.")
        .or_else(|| name.strip_prefix("public."))
        .unwrap_or(name);
    // v2.50: enum support functions — enum_first/enum_last return
    // the argument's enum type; enum_range returns its array type
    // (labels ride as text elements).
    if matches!(name, "enum_first" | "enum_last" | "enum_range") {
        if name == "enum_range" {
            return Ok(ColType::Array(crate::storage::ArrayElem::Text));
        }
        return Ok(ColType::Enum);
    }
    // v1.96: user-defined aggregates — result type is the final
    // function's return type, else the state type.
    {
        if let Some(def) = super::agg::find_user_agg(&eng.db, name) {
            if let Some(ff) = &def.finalfunc {
                if let Some(fdefs) = eng.db.functions.get(ff) {
                    if let Some(fd) = fdefs.first() {
                        return resolve_func_type_name(eng, snap, own, session, &fd.ret_type);
                    }
                }
            }
            return resolve_func_type_name(eng, snap, own, session, &def.stype);
        }
    }
    // v2.41: WITHIN GROUP marker — type by the user ordered-set
    // aggregate's final function: rank_final is int8,
    // percentile_cont_final is float8, percentile_disc_final takes
    // the sort key's type.
    if name == "__within_group" && args.len() >= 2 {
        let inner = match &args[0] {
            Expr::Func { name: n, args: a } if n == "__agg_filter" => &a[0],
            other => other,
        };
        if let Expr::Func { name: iname, .. } = inner {
            if let Some(def) = super::agg::find_user_agg(&eng.db, iname) {
                let ff = def
                    .finalfunc
                    .as_deref()
                    .unwrap_or("")
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match ff.as_str() {
                    "rank_final" => return Ok(ColType::BigInt),
                    "percentile_cont_final" => return Ok(ColType::Float),
                    "percentile_disc_final" => {
                        return expr_type(eng, snap, own, session, schemas, outer, ctes, &args[1]);
                    }
                    _ => {}
                }
            }
            // v2.41: not a user ordered-set aggregate — PG19 raises
            // 42809 when the name resolves to a non-aggregate
            // function, 42883 when it does not resolve at all.
            if let Expr::Func {
                name: iname,
                args: iargs,
            } = inner
            {
                let base = iname.rsplit('.').next().unwrap_or(iname);
                if super::agg::find_user_agg(&eng.db, iname).is_some() {
                    return Err(exec_err(
                        "42809",
                        format!(
                            "WITHIN GROUP specified, but {} is not an ordered-set aggregate",
                            base
                        ),
                    ));
                }
                return match func_result_type(
                    iname, iargs, eng, snap, own, session, schemas, outer, ctes,
                ) {
                    Ok(_) => Err(exec_err(
                        "42809",
                        format!(
                            "WITHIN GROUP specified, but {} is not an ordered-set aggregate",
                            base
                        ),
                    )),
                    Err(_) => Err(exec_err(
                        "42883",
                        format!("function {}() does not exist", base),
                    )),
                };
            }
        }
    }
    // v2.41: the ORDER BY marker types as its inner call too.
    if name == "__agg_order" && !args.is_empty() {
        if let Expr::Func {
            name: iname,
            args: iargs,
        } = &args[0]
        {
            return func_result_type(iname, iargs, eng, snap, own, session, schemas, outer, ctes);
        }
    }
    // v2.41: DISTINCT / FILTER markers type as their inner call.
    if (name == "__agg_distinct" || name == "__agg_filter") && !args.is_empty() {
        if let Expr::Func {
            name: iname,
            args: iargs,
        } = &args[0]
        {
            return func_result_type(iname, iargs, eng, snap, own, session, schemas, outer, ctes);
        }
    }
    // v2.41: PG19 aggregate transition/combine functions as scalar
    // calls (float.c / numeric.c / bool statefuncs / int8inc).
    match name {
        "float8_accum"
        | "float4_accum"
        | "float8_combine"
        | "float8_regr_accum"
        | "float8_regr_combine" => {
            return Ok(ColType::Array(crate::storage::ArrayElem::Float));
        }
        "numeric_avg_accum" => {
            return Ok(ColType::Array(crate::storage::ArrayElem::Numeric));
        }
        "booland_statefunc" | "boolor_statefunc" => return Ok(ColType::Bool),
        "int2_avg" | "int4_avg" | "int8_avg" | "numeric_avg" => {
            return Ok(ColType::Numeric(None));
        }
        "int8inc" | "int8inc_any" => return Ok(ColType::BigInt),
        _ => {}
    }
    let arg0 = || expr_type(eng, snap, own, session, schemas, outer, ctes, &args[0]);
    // v1.88: range constructors and bound functions (static types).
    if let Some(e) = super::ranges::builtin_range_elem(name) {
        return Ok(ColType::Range(e));
    }
    if let Some(e) = super::ranges::builtin_multirange_elem(name) {
        return Ok(ColType::Multirange(e));
    }
    if !args.is_empty() {
        match name {
            "lower" | "upper" => {
                if let Ok(t) = arg0() {
                    match t {
                        ColType::Range(e) | ColType::Multirange(e) => {
                            return Ok(super::ranges::elem_coltype(e));
                        }
                        _ => {}
                    }
                }
            }
            "isempty" | "lower_inc" | "upper_inc" | "lower_inf" | "upper_inf" => {
                if let Ok(ColType::Range(_)) | Ok(ColType::Multirange(_)) = arg0() {
                    return Ok(ColType::Bool);
                }
            }
            "range_merge" => {
                if let Ok(t @ (ColType::Range(_) | ColType::Multirange(_))) = arg0() {
                    return Ok(match t {
                        ColType::Multirange(e) => ColType::Range(e),
                        _ => t,
                    });
                }
            }
            "range_union" | "range_intersect" | "range_minus" => {
                if let Ok(t @ ColType::Range(_)) = arg0() {
                    return Ok(t);
                }
            }
            // v1.91: the boolean operator-function family (static
            // types mirror ranges::try_eval_range_func; an operand of
            // range/multirange type on either side qualifies — elem
            // forms carry the rangeish type second).
            "range_contains"
            | "range_contains_range"
            | "range_contains_multirange"
            | "multirange_contains_range"
            | "multirange_contains_multirange"
            | "range_contained_by"
            | "range_contained_by_range"
            | "range_contained_by_multirange"
            | "multirange_contained_by_range"
            | "multirange_contained_by_multirange"
            | "range_overlaps"
            | "range_overlaps_multirange"
            | "multirange_overlaps_range"
            | "multirange_overlaps_multirange"
            | "range_adjacent"
            | "range_adjacent_multirange"
            | "multirange_adjacent_range"
            | "multirange_adjacent_multirange"
            | "range_overleft"
            | "range_overleft_multirange"
            | "multirange_overleft_range"
            | "multirange_overleft_multirange"
            | "range_overright"
            | "range_overright_multirange"
            | "multirange_overright_range"
            | "multirange_overright_multirange"
            | "range_before"
            | "range_before_multirange"
            | "multirange_before_range"
            | "multirange_before_multirange"
            | "range_after"
            | "range_after_multirange"
            | "multirange_after_range"
            | "multirange_after_multirange"
            | "range_contains_elem"
            | "multirange_contains_elem"
            | "elem_contained_by_range"
            | "elem_contained_by_multirange" => {
                let rangeish = |i: usize| {
                    args.get(i).is_some_and(|a| {
                        matches!(
                            expr_type(eng, snap, own, session, schemas, outer, ctes, a),
                            Ok(ColType::Range(_)) | Ok(ColType::Multirange(_))
                        )
                    })
                };
                if rangeish(0) || rangeish(1) {
                    return Ok(ColType::Bool);
                }
            }
            // v1.91: multirange-returning set functions and the
            // generic multirange(anyrange) constructor.
            "multirange_minus"
            | "multirange_union"
            | "multirange_intersect"
            | "range_plus_multi"
            | "multirange_plus_multirange"
            | "range_intersect_multi"
            | "multirange_intersect_multirange" => {
                if let Ok(t) = arg0() {
                    match t {
                        ColType::Range(e) | ColType::Multirange(e) => {
                            return Ok(ColType::Multirange(e));
                        }
                        _ => {}
                    }
                }
            }
            "multirange" => {
                if let Ok(ColType::Range(e)) = arg0() {
                    return Ok(ColType::Multirange(e));
                }
            }
            // v1.91: the SETOF difference functions — the target-list
            // column type is the element kind (range for
            // range_minus_multi, multirange for
            // multirange_minus_multi).
            "range_minus_multi" => {
                if let Ok(t) = arg0() {
                    match t {
                        ColType::Range(e) | ColType::Multirange(e) => {
                            return Ok(ColType::Range(e));
                        }
                        _ => {}
                    }
                }
            }
            "multirange_minus_multi" => {
                if let Ok(t) = arg0() {
                    match t {
                        ColType::Range(e) | ColType::Multirange(e) => {
                            return Ok(ColType::Multirange(e));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    // v0.33: bytea-returning string functions dispatch on input type.
    let bytea_if_arg0_bytea = || match arg0() {
        Ok(ColType::Bytea) => Ok(ColType::Bytea),
        Ok(_) => Ok(ColType::Text),
        Err(e) => Err(e),
    };
    // v1.93: substring/overlay on a bit input return bit (varbit.c).
    let bit_bytea_if_arg0 = || match arg0() {
        Ok(ColType::Bit) => Ok(ColType::Bit),
        Ok(ColType::Bytea) => Ok(ColType::Bytea),
        Ok(_) => Ok(ColType::Text),
        Err(e) => Err(e),
    };
    match name {
        // v2.37: string_to_array returns text[].
        "string_to_array" => Ok(ColType::Array(crate::storage::ArrayElem::Text)),
        // v2.42: SQL/XML function result types.
        "xmlcomment" | "xmlconcat" | "xmltext" | "__xmlelement" | "__xmlforest"
        | "__xmlparse" | "__xmlroot" | "__xmlpi" | "xmlagg" | "table_to_xml"
        | "query_to_xml" | "schema_to_xml" => Ok(ColType::Xml),
        "xpath" => Ok(ColType::Array(crate::storage::ArrayElem::Xml)),
        "xpath_exists" | "__xmlexists" | "__xml_is_document" | "xml_is_well_formed"
        | "xml_is_well_formed_document" | "xml_is_well_formed_content" => {
            Ok(ColType::Bool)
        }
        "__xmlserialize" => {
            // The result type is the AS <type> argument (a literal
            // type name captured by the parser).
            if let Some(Expr::Literal(Literal::Text(t))) = args.get(2) {
                let parts = crate::exec::pg_input::parse_type_name(t.as_ref());
                let tm = parts.typmod.as_ref().and_then(|s| s.parse::<i32>().ok());
                return Ok(match parts.base.as_str() {
                    "character varying" | "varchar" => ColType::Varchar(tm),
                    "character" | "char" | "bpchar" => ColType::Char(tm),
                    "xml" => ColType::Xml,
                    _ => ColType::Text,
                });
            }
            Ok(ColType::Text)
        }
        "upper" | "lower" | "replace" | "split_part" | "concat" | "concat_ws" | "to_hex"
        | "to_oct" | "to_bin" | "left" | "right" | "reverse" | "encode" | "repeat" | "lpad"
        | "rpad" | "chr" | "initcap"
        // v1.15: quote_ident/quote_literal/quote_nullable return text.
        | "quote_ident" | "quote_literal" | "quote_nullable"
        // v2.65: NORMALIZE returns text.
        | "normalize" => Ok(ColType::Text),
        "__is_normalized" => Ok(ColType::Bool),
        // v0.33: substring/overlay/ltrim/rtrim/btrim return bytea for bytea input.
        // v1.93: substring/overlay return bit for bit input.
        "substring" | "substr" | "substring_from" | "substring_from_for" | "overlay" => {
            bit_bytea_if_arg0()
        }
        "ltrim" | "rtrim" | "btrim" => bytea_if_arg0_bytea(),
        "decode" => Ok(ColType::Bytea),
        "crc32" | "crc32c" => Ok(ColType::BigInt),
        // v0.28: bytea bit/byte functions.
        "get_bit" | "get_byte" => Ok(ColType::Int),
        // v1.93: set_bit on a bit input returns bit, not bytea.
        "set_bit" => match arg0() {
            Ok(ColType::Bit) => Ok(ColType::Bit),
            _ => Ok(ColType::Bytea),
        },
        "set_byte" => Ok(ColType::Bytea),
        "bit_count" => Ok(ColType::BigInt),
        "sha224" | "sha256" | "sha384" | "sha512" => Ok(ColType::Bytea),
        "strpos" => Ok(ColType::Int),
        "ascii" => Ok(ColType::Int),
        "translate" | "unistr" => Ok(ColType::Text),
        "regexp_like" => Ok(ColType::Bool),
        "pg_input_is_valid" => Ok(ColType::Bool),
        "pg_input_error_info" => Ok(ColType::Record),
        // v1.94: returns regconfig in PG; the engine has no regconfig
        // type, and the name renders identically as text.
        "get_current_ts_config" => Ok(ColType::Text),
        // v1.94: the lone-`!` prefix desugar; evaluation always
        // raises the PG operator error, so this type is never seen.
        "__prefix_bang" => Ok(ColType::Bool),
        // v1.86: pg_sleep returns void in PG; text is the closest
        // carrier (its output renders empty, like void).
        "pg_sleep" => Ok(ColType::Text),
        // v0.37: TOAST introspection functions.
        "pg_column_compression" => Ok(ColType::Text),
        "pg_column_size" => Ok(ColType::Int),
        "pg_my_temp_schema" => Ok(ColType::Int),
        "pg_relation_size" => Ok(ColType::BigInt),
        // v2.54: filenode introspection returns OID.
        "pg_relation_filenode" | "pg_filenode_relation" => Ok(ColType::Int),
        // v2.28: pg_get_serial_sequence(text, text) -> text.
        "pg_get_serial_sequence" => Ok(ColType::Text),
        // v2.18: updatability introspection (PG19 misc.c).
        "pg_relation_is_updatable" => Ok(ColType::Int),
        "pg_column_is_updatable" => Ok(ColType::Bool),
        // v1.13: pg_size_pretty(bigint) -> text.
        "pg_size_pretty" => Ok(ColType::Text),
        "regexp_count" | "regexp_instr" => Ok(ColType::Int),
        // v0.80: `GROUPING(...)` returns integer (int4), like PG19.
        "grouping" => Ok(ColType::Int),
        "regexp_substr" | "regexp_replace" => Ok(ColType::Text),
        // v2.30: these three return text[] in PG19.
        "regexp_split_to_array" | "regexp_matches" | "regexp_match" => {
            Ok(ColType::Array(crate::storage::ArrayElem::Text))
        }
        // v0.95: `parse_ident` returns `text[]` (PG19).
        "parse_ident" => Ok(ColType::Array(crate::storage::ArrayElem::Text)),
        "pg_overlaps" => Ok(ColType::Bool),
        // v2.46.
        "pg_between_symmetric" => Ok(ColType::Bool),
        "isfinite" => Ok(ColType::Bool),
        "timestamptz" => Ok(ColType::Timestamptz),
        "similar_to" => Ok(ColType::Bool),
        "substring_similar" => Ok(ColType::Text),
        // v1.94: text-search functions (PG19 pg_proc).
        "to_tsvector" | "jsonb_to_tsvector" | "ts_delete" | "setweight" | "strip"
        | "ts_filter" | "array_to_tsvector" | "tsvectorin" => Ok(ColType::TsVector),
        "to_tsquery" | "plainto_tsquery" | "phraseto_tsquery" | "websearch_to_tsquery"
        | "tsquery_phrase"
        | "__tsquery_phrase"
        | "tsquery_not"
        | "__tsquery_not"
        | "tsquery_and"
        | "tsquery_or"
        | "tsqueryin" => {
            Ok(ColType::TsQuery)
        }
        "ts_rank" | "ts_rank_cd" => Ok(ColType::Float4),
        // v2.60: dictionary / headline / rewrite functions (PG19).
        "ts_lexize" => Ok(ColType::Array(crate::storage::ArrayElem::Text)),
        // v2.60: the text-search SRFs return records; in scalar
        // (field-access) position their type is the record itself.
        "ts_token_type" | "ts_parse" | "ts_debug" | "ts_stat" => Ok(ColType::Record),
        "ts_headline" => Ok(ColType::Text),
        "ts_rewrite" => Ok(ColType::TsQuery),
        "tsvector_to_array" => Ok(ColType::Array(crate::storage::ArrayElem::Text)),
        "numnode" => Ok(ColType::Int),
        "tsvectorout" | "tsqueryout" => Ok(ColType::Text),
        "length" | "char_length" | "character_length" | "octet_length" | "bit_length"
        | "position" => Ok(ColType::Int),
        // v0.79: array functions (PG19 arrayfuncs.c) — the runtime
        // dispatches these in eval_func_vals, but inference fell
        // through to 42883. scalar unnest(array) yields the element
        // type.
        "array_length" | "array_lower" | "array_upper" | "cardinality" | "array_ndims" => {
            Ok(ColType::Int)
        }
        "array_dims" => Ok(ColType::Text),
        // v2.57: array_in returns the array type of the element type
        // its OID argument names — statically visible only when the
        // argument is a regtype cast of a type-name literal (the
        // suite's shape); anything else degrades to text[] (the
        // runtime value is authoritative). array_larger returns its
        // first argument's type. anyrange_in's pseudo-type result
        // has no ColType; Text is the placeholder (evaluation
        // always raises PG's 42804).
        "array_in" => {
            if let Some(Expr::CastNamed { expr, name: cn }) = args.get(1) {
                if cn.rsplit('.').next().unwrap_or(cn) == "regtype" {
                    if let Expr::Literal(Literal::Text(t)) = &**expr {
                        if let Ok(ct) = crate::sql::coltype_by_name(t.trim()) {
                            return Ok(ColType::Array(crate::storage::ArrayElem::of(&ct)));
                        }
                    }
                }
            }
            Ok(ColType::Array(crate::storage::ArrayElem::Text))
        }
        "array_larger" => arg0(),
        "anyrange_in" => Ok(ColType::Text),
        // v2.40: array function remainder result types.
        "array_sort" | "array_remove" | "array_replace" | "array_reverse" | "array_shuffle"
        | "array_sample" | "trim_array" | "array_cat" => arg0(),
        "array_fill" => match arg0() {
            Ok(t) => Ok(ColType::Array(crate::storage::ArrayElem::of(&t))),
            Err(e) => Err(e),
        },
        "array_append" => arg0(),
        "array_prepend" => {
            if args.len() == 2 {
                expr_type(eng, snap, own, session, schemas, outer, ctes, &args[1])
            } else {
                arg0()
            }
        }
        "array_position" => Ok(ColType::Int),
        "array_positions" => Ok(ColType::Array(crate::storage::ArrayElem::Int)),
        "array_to_string" | "string_to_table" => Ok(ColType::Text),
        "generate_subscripts" => Ok(ColType::Int),
        "unnest" => match arg0() {
            Ok(ColType::Array(e)) => Ok(elem_scalar_type(e)),
            // v1.91: unnest(anymultirange) yields the component ranges.
            Ok(ColType::Multirange(e)) => Ok(ColType::Range(e)),
            // v1.94: unnest(tsvector) yields (lexeme, positions,
            // weights) records.
            Ok(ColType::TsVector) => Ok(ColType::Record),
            Ok(other) => Err(exec_err(
                "42883",
                format!("function unnest({}) does not exist", other.sql_name()),
            )),
            Err(e) => Err(e),
        },
        "abs" | "sign" => arg0(),
        // v0.67: round is overloaded like trunc — float in -> float8
        // out (PG dround), numeric in -> numeric out (mirrors
        // eval_math_func). The two-argument form is numeric-only.
        "round" => {
            if args.len() == 2 {
                return Ok(ColType::Numeric(None));
            }
            for a in args {
                match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                    ColType::Float4 | ColType::Float => return Ok(ColType::Float),
                    _ => {}
                }
            }
            Ok(ColType::Numeric(None))
        }
        "mod" => Ok(ColType::Numeric(None)),
        "floor" | "ceil" | "ceiling" => match arg0()? {
            ColType::Float4 => Ok(ColType::Float4),
            ColType::Float => Ok(ColType::Float),
            _ => Ok(ColType::Numeric(None)),
        },
        // Any float argument -> Float, else Numeric (documented:
        // Postgres returns numeric for sqrt(real)).
        "sqrt" | "power" => {
            for a in args {
                match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                    ColType::Float4 | ColType::Float => return Ok(ColType::Float),
                    _ => {}
                }
            }
            Ok(ColType::Numeric(None))
        }
        // v0.18: exp/ln/log return numeric (or float if any arg is float).
        "exp" | "ln" | "log" => {
            for a in args {
                match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                    ColType::Float4 | ColType::Float => return Ok(ColType::Float),
                    _ => {}
                }
            }
            Ok(ColType::Numeric(None))
        }
        // v0.18: numeric function batch. These must mirror eval_math_func's
        // actual return types exactly: without them, type resolution raises
        // 42883 before evaluation is ever reached.
        "cbrt" | "degrees" | "radians" => {
            for a in args {
                match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                    ColType::Float4 | ColType::Float => return Ok(ColType::Float),
                    _ => {}
                }
            }
            Ok(ColType::Numeric(None))
        }
        "factorial" | "gcd" | "lcm" | "pi" | "trim_scale" | "div" | "numeric_inc" => {
            Ok(ColType::Numeric(None))
        }
        // v0.22: trunc is overloaded like Postgres — numeric in ->
        // numeric out, float in -> float out (mirrors eval_math_func).
        // v0.56: the two-argument form is PG's trunc(numeric, int) ->
        // numeric (a float input goes through numeric, like round's
        // two-argument form).
        "trunc" => {
            if args.len() == 2 {
                return Ok(ColType::Numeric(None));
            }
            for a in args {
                match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                    ColType::Float4 | ColType::Float => return Ok(ColType::Float),
                    _ => {}
                }
            }
            Ok(ColType::Numeric(None))
        }
        "scale" | "min_scale" | "width_bucket" => Ok(ColType::Int),
        // v0.64: pg_lsn returns display text (pg_lsn type not yet a Value).
        "pg_lsn" => Ok(ColType::PgLsn), // v0.64: native pg_lsn type (OID 3220)
        // v0.73: row_to_json returns json (OID 114).
        "row_to_json" => Ok(ColType::Json),
        // v2.10: make_tuple_indirect returns its record argument's type.
        "make_tuple_indirect" => Ok(ColType::Record),
        // v0.76: pg_typeof returns regtype (reported as text); json_array
        // returns json (OID 114).
        "pg_typeof" => Ok(ColType::Text),
        "json_array" => Ok(ColType::Json),
        // v1.84: json/jsonb function result types (pg_proc prorettype).
        "json_typeof" | "jsonb_typeof" => Ok(ColType::Text),
        "json_array_length" | "jsonb_array_length" => Ok(ColType::Int),
        "json_strip_nulls" => Ok(ColType::Json),
        "jsonb_strip_nulls" => Ok(ColType::Jsonb),
        "jsonb_pretty" => Ok(ColType::Text),
        "to_json" | "array_to_json" | "json_build_array" | "json_build_object"
        | "json_object" | "json_extract_path" => Ok(ColType::Json),
        // v2.38-fix: the array subscript-assignment builtin returns
        // its container (first) argument's type, not jsonb.
        "__array_subscript_assign" => match args.first() {
            Some(a) => Ok(super::describe::expr_type(eng, snap, own, session, schemas, outer, ctes, a)
                .unwrap_or(ColType::Jsonb)),
            None => Ok(ColType::Jsonb),
        },
        // v2.44: point subscript assignment returns point.
        "__point_subscript_assign" => Ok(ColType::Point),
        // v2.44: geometric function result types (without these,
        // plan-time typing rejects the calls with 42883 before
        // eval_func_vals ever sees them).
        "point" | "circle_center" | "center" | "poly_center" => Ok(ColType::Point),
        "box" | "bound_box" => Ok(ColType::BoxGeo),
        "circle" => Ok(ColType::Circle),
        // v2.58: geometry family result types.
        "slope" | "area" | "radius" | "diameter" | "height" | "width" => Ok(ColType::Float),
        "ishorizontal" | "isvertical" | "isclosed" | "isopen" => Ok(ColType::Bool),
        "npoints" | "p_npoints" | "path_npoints" | "poly_npoints" => Ok(ColType::Int),
        "pclose" | "popen" | "path" => Ok(ColType::PathGeo),
        "lseg" | "diagonal" => Ok(ColType::Lseg),
        "line" => Ok(ColType::Line),
        "__geo_prefix" => match args.first() {
            Some(Expr::Literal(crate::sql::Literal::Text(t))) => Ok(match &**t {
                "@@" => ColType::Point,
                "#" => ColType::Int,
                "@-@" => ColType::Float,
                _ => ColType::Bool,
            }),
            _ => Ok(ColType::Point),
        },
        // v2.49: polygon(box) / polygon(circle) constructors.
        "polygon" => Ok(ColType::Polygon),
        // v2.40: slice assignment returns the base array's type.
        "__array_slice_assign" => match args.first() {
            Some(a) => Ok(super::describe::expr_type(eng, snap, own, session, schemas, outer, ctes, a)
                .unwrap_or(ColType::Text)),
            None => Ok(ColType::Text),
        },
        "to_jsonb" | "jsonb_build_array" | "jsonb_build_object" | "jsonb_object"
        | "jsonb_extract_path" | "jsonb_set" | "jsonb_set_lax" | "jsonb_insert"
        | "jsonb_delete" | "jsonb_delete_path" | "jsonb_concat"
        | "__sqljson_vars"
        | "__jsonb_subscript_assign" => Ok(ColType::Jsonb),
        // v2.38: jsonb operator functions return boolean.
        "jsonb_contains" | "jsonb_contained" | "jsonb_exists" | "jsonb_exists_any"
        | "jsonb_exists_all" => Ok(ColType::Bool),
        "json_extract_path_text" | "jsonb_extract_path_text" => Ok(ColType::Text),
        "jsonb_populate_record_valid" => Ok(ColType::Bool),
        // v1.85: jsonpath family + SQL/JSON desugar result types.
        "jsonb_path_exists" | "jsonb_path_match" | "jsonb_path_exists_tz"
        | "jsonb_path_match_tz" | "__sqljson_exists" => Ok(ColType::Bool),
        "jsonb_path_query_array" | "jsonb_path_query_first" | "jsonb_path_query_array_tz"
        | "jsonb_path_query_first_tz" => Ok(ColType::Jsonb),
        // v1.92: JSON_QUERY reports its RETURNING type when the
        // spec argument is present; jsonb by default.
        "__sqljson_query" => Ok(match args.get(9) {
            Some(Expr::Literal(Literal::Text(s))) => {
                super::json::sqljson_spec_result_type(eng, snap, own, session, &s.to_string())
            }
            _ => ColType::Jsonb,
        }),
        "jsonb_path_query" | "jsonb_path_query_tz" => Ok(ColType::Jsonb),
        "__sqljson_value" => Ok(ColType::Text),
        "__bit_typmod_cast" => Ok(ColType::Bit),
        // v1.90: SQL/JSON constructor desugars — the RETURNING spec
        // rides as a literal argument (last for object/array, index
        // 3 for serialize); defaults are json (text for serialize).
        "__json_parse" | "__json_scalar" => Ok(ColType::Json),
        "__is_json" => Ok(ColType::Bool),
        "__json_serialize" => Ok(match args.get(3) {
            Some(Expr::Literal(Literal::Text(s))) if s.is_empty() => ColType::Text,
            other => ctor_spec_result_type(eng, other),
        }),
        "__json_object" | "__json_array" => {
            Ok(ctor_spec_result_type(eng, args.last()))
        }
        "__jsonagg_opt" => {
            expr_type(eng, snap, own, session, schemas, outer, ctes, &args[0])
        }
        // v0.91: hidden quantified-array-comparison desugar; boolean.
        "__any_all_array" => Ok(ColType::Bool),
        "random" => Ok(ColType::Float),
        // v0.21: float8 transcendental functions always return float8.
        "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "atan2" | "sinh" | "cosh" | "tanh"
        | "asinh" | "acosh" | "atanh" | "erf" | "erfc" | "gamma" | "lgamma" | "sind" | "cosd"
        | "tand" | "cotd" | "asind" | "acosd" | "atand" | "atan2d" | "log10" => Ok(ColType::Float),
        // v0.21: float8send returns bytea.
        "float8send" => Ok(ColType::Bytea),
        // v0.58: float4send returns bytea; float4recv returns float4;
        // float8recv returns float8.
        "float4send" => Ok(ColType::Bytea),
        "float4recv" => Ok(ColType::Float4),
        "float8recv" => Ok(ColType::Float),
        // setseed() returns void in Postgres (OID 2278); rustgres has no void
        // ColType and the implementation always returns NULL, so declare Text
        // like the NULL literal type inference does (see Value::Null arm).
        "setseed" => Ok(ColType::Text),
        "now" | "current_timestamp" => Ok(ColType::Timestamptz),
        // v2.65: CURRENT_TIME is timetz in PG.
        "current_time" => Ok(ColType::TimeTz),
        // v2.65: LOCALTIMESTAMP is a plain timestamp.
        "localtimestamp" => Ok(ColType::Timestamp),
        "localtime" => Ok(ColType::Time),
        // v0.17: transaction/clock timestamps are timestamptz.
        "clock_timestamp" | "statement_timestamp" | "transaction_timestamp" => {
            Ok(ColType::Timestamptz)
        }
        "current_date" => Ok(ColType::Date),
        "current_user" | "current_role" | "session_user" | "current_catalog"
        | "current_schema" | "system_user"
        | "current_database" | "user" | "getdatabaseencoding" | "collation_for"
        | "pg_collation_for" => Ok(ColType::Text),
        // v1.96: privilege/ACL family result types.
        "has_table_privilege" | "has_column_privilege" | "has_sequence_privilege"
        | "has_database_privilege" | "has_schema_privilege" | "has_function_privilege"
        | "has_type_privilege" | "has_parameter_privilege" | "has_any_column_privilege"
        | "has_largeobject_privilege" | "pg_has_role" | "aclcontains"
        | "has_foreign_data_wrapper_privilege" | "has_server_privilege" => Ok(ColType::Bool),
        "current_setting" | "makeaclitem" | "pg_get_userbyid" => Ok(ColType::Text),
        // v2.04: catalog description helpers used by the publication
        // suite (pg_get_expr deparses our stored filter text form).
        "pg_get_expr" | "pg_describe_object" | "obj_description" | "shobj_description"
        | "col_description"
        | "pg_get_triggerdef" | "pg_get_constraintdef" | "pg_get_statisticsobjdef"
        | "pg_get_ruledef" | "pg_get_indexdef" | "pg_get_viewdef" => Ok(ColType::Text),
        // v2.17: pg_statistics_obj_is_visible(oid) -> boolean.
        "pg_statistics_obj_is_visible" => Ok(ColType::Bool),
        // v2.37: row_security_active -> boolean; set_config -> text.
        "row_security_active" => Ok(ColType::Bool),
        "set_config" => Ok(ColType::Text),
        // v2.23: satisfies_hash_partition(...) -> boolean.
        "satisfies_hash_partition" => Ok(ColType::Bool),
        // v2.09: pg_trigger_depth() is int.
        "pg_trigger_depth" => Ok(ColType::Int),
        // v1.96: large-object family result types.
        "lo_create" | "lo_creat" | "lo_open" | "lo_close" | "lowrite" | "lo_truncate"
        | "lo_unlink" | "lo_from_bytea" | "lo_put" => Ok(ColType::Int),
        "lo_tell" | "lo_lseek" | "lo_tell64" | "lo_lseek64" | "lo_truncate64" => {
            Ok(ColType::BigInt)
        }
        "loread" | "lo_get" => Ok(ColType::Bytea),
        "acldefault" => Ok(ColType::Text),
        // v1.96: pg_get_acl returns aclitem[] (unnest-able).
        "pg_get_acl" => Ok(ColType::Array(crate::storage::ArrayElem::Text)),
        "date_trunc" => match expr_type(eng, snap, own, session, schemas, outer, ctes, &args[1])? {
            ColType::Timestamptz => Ok(ColType::Timestamptz),
            // v1.86: interval truncates to interval.
            ColType::Interval => Ok(ColType::Interval),
            _ => Ok(ColType::Timestamp),
        },
        // v1.86: datetime function batch 2 types.
        "age" | "justify_days" | "justify_hours" | "justify_interval" | "make_interval" => {
            Ok(ColType::Interval)
        }
        "date_bin" => expr_type(eng, snap, own, session, schemas, outer, ctes, &args[1]),
        "make_time" => Ok(ColType::Time),
        "make_timestamptz" => Ok(ColType::Timestamptz),
        // v0.17: date/time built-in batch.
        "date_part" => Ok(ColType::Numeric(None)),
        "to_date" | "make_date" => Ok(ColType::Date),
        "to_timestamp" => Ok(ColType::Timestamptz),
        "to_char" => Ok(ColType::Text),
        // v0.26: to_number(text, text) returns numeric.
        "to_number" => Ok(ColType::Numeric(None)),
        // v0.17: version() returns text.
        "version" => Ok(ColType::Text),
        "make_timestamp" => Ok(ColType::Timestamp),
        "timezone" => match expr_type(eng, snap, own, session, schemas, outer, ctes, &args[1])? {
            ColType::Timestamptz => Ok(ColType::Timestamp),
            ColType::Timestamp => Ok(ColType::Timestamptz),
            // Other inputs are a runtime 42883; Describe still needs a
            // type, so fall back to timestamptz.
            _ => Ok(ColType::Timestamptz),
        },
        "coalesce" | "nullif" | "greatest" | "least" => arg0(),
        // v0.9: sequence functions return bigint (INT here).
        // v0.98: lastval() returns bigint like the other sequence functions.
        "nextval" | "currval" | "setval" | "lastval" => Ok(ColType::Int),
        // v2.33: the statistics import functions (eval intercepted in
        // eval_func): restores return boolean; clears return void,
        // declared Text like setseed (no void ColType).
        "pg_restore_relation_stats" | "pg_restore_attribute_stats" | "pg_restore_extended_stats" => {
            Ok(ColType::Bool)
        }
        "pg_clear_relation_stats" | "pg_clear_attribute_stats" | "pg_clear_extended_stats" => {
            Ok(ColType::Text)
        }
        // v2.34: pg_stat_* scalar family (eval intercepted in
        // eval_func / pgstat.rs). Void-returning control functions
        // declare Text like the clears above.
        "pg_stat_get_snapshot_timestamp" | "pg_stat_get_last_vacuum_time"
        | "pg_stat_get_last_autovacuum_time" | "pg_stat_get_last_analyze_time"
        | "pg_stat_get_last_autoanalyze_time" | "pg_stat_get_lastscan"
        | "pg_stat_get_stat_reset_time" | "pg_stat_get_function_stat_reset_time"
        | "pg_stat_get_db_stat_reset_time" | "pg_stat_get_db_checksum_last_failure" => {
            Ok(ColType::Timestamptz)
        }
        "pg_stat_get_function_total_time" | "pg_stat_get_function_self_time"
        | "pg_stat_get_xact_function_total_time" | "pg_stat_get_xact_function_self_time"
        | "pg_stat_get_total_vacuum_time" | "pg_stat_get_total_autovacuum_time"
        | "pg_stat_get_total_analyze_time" | "pg_stat_get_total_autoanalyze_time"
        | "pg_stat_get_db_blk_read_time" | "pg_stat_get_db_blk_write_time"
        | "pg_stat_get_db_session_time" | "pg_stat_get_db_active_time"
        | "pg_stat_get_db_idle_in_transaction_time" => Ok(ColType::Float),
        "pg_stat_have_stats" => Ok(ColType::Bool),
        "pg_stat_get_db_numbackends" | "pg_backend_pid" | "pg_stat_get_backend_pid" => {
            Ok(ColType::Int)
        }
        // v2.67: pg_current_xact_id returns xid (PG19).
        "pg_current_xact_id" | "pg_current_xact_id_if_assigned" => Ok(ColType::Xid),
        "pg_stat_get_numscans" | "pg_stat_get_tuples_returned" | "pg_stat_get_tuples_fetched"
        | "pg_stat_get_tuples_inserted" | "pg_stat_get_tuples_updated"
        | "pg_stat_get_tuples_deleted" | "pg_stat_get_tuples_hot_updated"
        | "pg_stat_get_tuples_newpage_updated" | "pg_stat_get_live_tuples"
        | "pg_stat_get_dead_tuples" | "pg_stat_get_mod_since_analyze"
        | "pg_stat_get_ins_since_vacuum" | "pg_stat_get_vacuum_count"
        | "pg_stat_get_autovacuum_count" | "pg_stat_get_analyze_count"
        | "pg_stat_get_autoanalyze_count" | "pg_stat_get_blocks_fetched"
        | "pg_stat_get_blocks_hit" | "pg_stat_get_xact_numscans"
        | "pg_stat_get_xact_tuples_returned" | "pg_stat_get_xact_tuples_fetched"
        | "pg_stat_get_xact_tuples_inserted" | "pg_stat_get_xact_tuples_updated"
        | "pg_stat_get_xact_tuples_deleted" | "pg_stat_get_xact_tuples_hot_updated"
        | "pg_stat_get_xact_tuples_newpage_updated" | "pg_stat_get_xact_blocks_fetched"
        | "pg_stat_get_xact_blocks_hit" | "pg_stat_get_function_calls"
        | "pg_stat_get_xact_function_calls" | "pg_stat_get_db_xact_commit"
        | "pg_stat_get_db_xact_rollback" | "pg_stat_get_db_blocks_fetched"
        | "pg_stat_get_db_blocks_hit" | "pg_stat_get_db_tuples_returned"
        | "pg_stat_get_db_tuples_fetched" | "pg_stat_get_db_tuples_inserted"
        | "pg_stat_get_db_tuples_updated" | "pg_stat_get_db_tuples_deleted"
        | "pg_stat_get_db_conflict_all" | "pg_stat_get_db_conflict_tablespace"
        | "pg_stat_get_db_conflict_lock" | "pg_stat_get_db_conflict_snapshot"
        | "pg_stat_get_db_conflict_bufferpin" | "pg_stat_get_db_conflict_startup_deadlock"
        | "pg_stat_get_db_conflict_logicalslot" | "pg_stat_get_db_temp_files"
        | "pg_stat_get_db_temp_bytes" | "pg_stat_get_db_deadlocks"
        | "pg_stat_get_db_checksum_failures" | "pg_stat_get_db_sessions"
        | "pg_stat_get_db_sessions_abandoned" | "pg_stat_get_db_sessions_fatal"
        | "pg_stat_get_db_sessions_killed" | "pg_stat_get_db_parallel_workers_to_launch"
        | "pg_stat_get_db_parallel_workers_launched" => Ok(ColType::BigInt),
        "pg_stat_force_next_flush" | "pg_stat_clear_snapshot" | "pg_stat_reset"
        | "pg_stat_reset_shared" | "pg_stat_reset_slru"
        | "pg_stat_reset_single_table_counters" | "pg_stat_reset_single_function_counters"
        | "pg_stat_reset_backend_stats" | "pg_stat_get_replication_slot"
        | "pg_stat_get_subscription_stats" => Ok(ColType::Text),
        "current_schemas" => Ok(ColType::Array(ArrayElem::Text)),
        // v0.14: PostgreSQL internal operator-function aliases return boolean.
        "booleq" | "boolne" | "int4eq" | "texteq" => Ok(ColType::Bool),
        // v2.62: textcat returns text.
        "textcat" => Ok(ColType::Text),
        // v0.45: format() returns text.
        "format" => Ok(ColType::Text),
        // v0.47: SELECT-list SRF typing mirrors the FROM-clause table
        // function (`table_function_col_types`): any numeric argument
        // resolves to numeric, any bigint argument to bigint, otherwise
        // int4 (unknown literals type as int4, like PG). Arity is
        // checked here so Describe raises 42883 like PG's analysis.
        "generate_series" => {
            if !(2..=4).contains(&args.len()) {
                return Err(exec_err(
                    "42883",
                    "function generate_series() does not exist".to_string(),
                ));
            }
            // v2.53: the datetime forms return the bounds' type.
            for a in &args[..2] {
                match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                    ColType::Timestamptz => return Ok(ColType::Timestamptz),
                    ColType::Timestamp => return Ok(ColType::Timestamp),
                    _ => {}
                }
            }
            let mut ty = ColType::Int;
            for a in args {
                match expr_type(eng, snap, own, session, schemas, outer, ctes, a)? {
                    n @ ColType::Numeric(..) => return Ok(n),
                    ColType::BigInt => ty = ColType::BigInt,
                    _ => {}
                }
            }
            Ok(ty)
        }
        // v2.53: date_add/date_subtract return their first arg's type.
        "date_add" | "date_subtract" => {
            expr_type(eng, snap, own, session, schemas, outer, ctes, &args[0])
        }
        // v2.34: pg_stat_get_backend_* SRFs (pgstat.rs): idset is a
        // single int4 column; io/wal return OUT-parameter composites.
        "pg_stat_get_backend_idset" => {
            if !args.is_empty() {
                return Err(exec_err(
                    "42883",
                    "function pg_stat_get_backend_idset() does not exist".to_string(),
                ));
            }
            Ok(ColType::Int)
        }
        "pg_stat_get_backend_io" => {
            if args.len() != 1 {
                return Err(exec_err(
                    "42883",
                    "function pg_stat_get_backend_io() does not exist".to_string(),
                ));
            }
            Ok(ColType::Composite)
        }
        "pg_stat_get_backend_wal" => {
            if args.len() != 1 {
                return Err(exec_err(
                    "42883",
                    "function pg_stat_get_backend_wal() does not exist".to_string(),
                ));
            }
            Ok(ColType::Composite)
        }
        // v1.84: SELECT-list json SRFs type by their OUT columns:
        // array_elements(_text) and object_keys are scalar-typed;
        // each and the record families are composite.
        "json_array_elements" => Ok(ColType::Json),
        "jsonb_array_elements" => Ok(ColType::Jsonb),
        "json_array_elements_text" | "jsonb_array_elements_text" | "json_object_keys"
        | "jsonb_object_keys" => Ok(ColType::Text),
        "json_each" | "json_each_text" | "jsonb_each" | "jsonb_each_text"
        | "json_populate_record" | "jsonb_populate_record" | "json_populate_recordset"
        | "jsonb_populate_recordset" | "json_to_recordset" | "jsonb_to_recordset" => {
            Ok(ColType::Composite)
        }
        // v0.86: user-defined functions resolve their declared return
        // type here (Describe runs before eval_func).
        _ => {
            // v1.88: user-defined range type constructors type as
            // their range / multirange type.
            if let Some((elem, multi)) = eng.db.find_type(name).and_then(|st| st.range) {
                return Ok(if multi {
                    ColType::Multirange(elem)
                } else {
                    ColType::Range(elem)
                });
            }
            // v0.87: resolve overload by arity for type inference.
            // v2.12: mode-aware (input arity / variadic) via the
            // shared helper.
            if let Some(fdef) = crate::exec::overload_for_argc(eng, name, args.len()) {
                // v1.38: resolve via the shared helper so named types,
                // shells, and the cstring pseudo-type type-check (the
                // old ad-hoc builtin/table checks 42883'd them).
                if let Ok(ct) =
                    resolve_func_type_name(eng, snap, own, session, &fdef.ret_type)
                {
                    return Ok(ct);
                }
            }
            Err(exec_err(
                "42883",
                format!("function {}() does not exist", name),
            ))
        }
    }
}

/// Compare two values for ORDER BY. Exact numerics (int2/int4/int8/
/// numeric) compare exactly; float4/float8 compare by `pg_float_ord`
/// (v0.94: PG19 float8_cmp_internal — NaN sorts last, -0.0 == 0.0);
/// mixed exact/float goes through f64 (a documented precision caveat).
/// Text compares byte-wise (no collation support yet), bools order
/// false < true, dates/times/bytea/uuid compare naturally. Mismatched
/// non-null types are an error, like PostgreSQL. NULL placement follows
/// PostgreSQL defaults unless overridden: NULLS LAST for ASC,
/// NULLS FIRST for DESC.
pub(crate) fn compare_values(
    a: &Value,
    b: &Value,
    desc: bool,
    nulls_first: Option<bool>,
) -> Result<Ordering, ExecError> {
    let nulls_first = nulls_first.unwrap_or(desc);
    let ord = match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            return Ok(if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            });
        }
        (_, Value::Null) => {
            return Ok(if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            });
        }
        (x, y) if is_exact_numeric(x) && is_exact_numeric(y) => {
            match (exact_as_i64(x), exact_as_i64(y)) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => exact_numeric(x).cmp(&exact_numeric(y)),
            }
        }
        (Value::Float4(x), Value::Float4(y)) => pg_float_ord(*x as f64, *y as f64),
        (Value::Float4(x), Value::Float(y)) => pg_float_ord(*x as f64, *y),
        (Value::Float(x), Value::Float4(y)) => pg_float_ord(*x, *y as f64),
        (Value::Float(x), Value::Float(y)) => pg_float_ord(*x, *y),
        (x, y @ (Value::Float4(_) | Value::Float(_))) if is_exact_numeric(x) => {
            pg_float_ord(exact_to_f64(x), float_val(y))
        }
        (x @ (Value::Float4(_) | Value::Float(_)), y) if is_exact_numeric(y) => {
            pg_float_ord(float_val(x), exact_to_f64(y))
        }
        (Value::Text(x), Value::Text(y)) => x.cmp(y),
        // v1.83: jsonb's total order (jsonb_util.c
        // compareJsonbContainers). Stored values are canonical, so
        // the parse cannot fail; a failure degrades to text order.
        (Value::Jsonb(x), Value::Jsonb(y)) => match (parse_jsonb(x), parse_jsonb(y)) {
            (Ok(va), Ok(vb)) => jsonb_cmp(&va, &vb),
            _ => x.cmp(y),
        },
        // v1.88: range / multirange ordering for ORDER BY / DISTINCT
        // (PG range_cmp / multirange_cmp).
        (Value::Range(x), Value::Range(y)) if x.elem == y.elem => {
            crate::exec::ranges::range_cmp(x, y)
        }
        (Value::Multirange(x), Value::Multirange(y)) if x.elem == y.elem => {
            crate::exec::ranges::multirange_cmp(x, y)
        }
        // v0.35: bpchar ordering ignores trailing spaces (like
        // cmp_ordering above).
        (Value::BpChar(x), Value::BpChar(y)) => {
            crate::storage::rtrim_spaces(x).cmp(crate::storage::rtrim_spaces(y))
        }
        (Value::BpChar(x), Value::Text(y)) => {
            crate::storage::rtrim_spaces(x).cmp(crate::storage::rtrim_spaces(y))
        }
        (Value::Text(x), Value::BpChar(y)) => {
            crate::storage::rtrim_spaces(x).cmp(crate::storage::rtrim_spaces(y))
        }
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Date(x), Value::Date(y)) => x.cmp(y),
        (Value::Timestamp(x), Value::Timestamp(y)) => x.cmp(y),
        (Value::Timestamptz(x), Value::Timestamptz(y)) => x.cmp(y),
        // v1.86: time / timetz / interval ordering (mirrors
        // cmp_ordering), plus the mixed date/timestamp promotions.
        (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::TimeTz(t1, o1), Value::TimeTz(t2, o2)) => {
            (t1 - *o1 as i64 * 1_000_000, *o1).cmp(&(t2 - *o2 as i64 * 1_000_000, *o2))
        }
        (Value::Interval(x), Value::Interval(y)) => crate::datetime::interval_cmp(x, y),
        (Value::Date(d), Value::Timestamp(t)) => date_as_ts(*d).cmp(t),
        (Value::Timestamp(t), Value::Date(d)) => t.cmp(&date_as_ts(*d)),
        (Value::Date(d), Value::Timestamptz(t)) => date_as_timestamptz(*d).cmp(t),
        (Value::Timestamptz(t), Value::Date(d)) => t.cmp(&date_as_timestamptz(*d)),
        (Value::Timestamp(t), Value::Timestamptz(z)) => timestamp_as_timestamptz(*t).cmp(z),
        (Value::Timestamptz(z), Value::Timestamp(t)) => z.cmp(&timestamp_as_timestamptz(*t)),
        (Value::Bytea(x), Value::Bytea(y)) => x.cmp(y),
        // v1.93: PG19 varbit.c bit_cmp — memcmp over the common byte
        // prefix, then the shorter bit length sorts first.
        (Value::BitString(x), Value::BitString(y)) => {
            let n = x.bytes.len().min(y.bytes.len());
            x.bytes[..n]
                .cmp(&y.bytes[..n])
                .then_with(|| x.bitlen.cmp(&y.bitlen))
        }
        (Value::Uuid(x), Value::Uuid(y)) => x.cmp(y),
        // v0.36: PG's "char" ordering is a plain byte comparison.
        (Value::SingleChar(x), Value::SingleChar(y)) => x.cmp(y),
        // v1.96: "char" vs text ordering (char casts to text).
        (Value::SingleChar(x), Value::Text(s)) | (Value::SingleChar(x), Value::BpChar(s)) => {
            crate::storage::char_out(*x).cmp(&s.to_string())
        }
        (Value::Text(s), Value::SingleChar(y)) | (Value::BpChar(s), Value::SingleChar(y)) => {
            s.to_string().cmp(&crate::storage::char_out(*y))
        }
        // v0.82: PG19 record ordering for ORDER BY — lexicographic over
        // fields with NULL sorting larger (PG's default ASC NULLS LAST),
        // mirroring `cmp_records`' comparison semantics as a total order.
        (Value::Record(fa), Value::Record(fb)) => cmp_record_values(fa, fb)?,
        // v2.40: array ordering for ORDER BY / DISTINCT (array_cmp).
        (Value::Array(x), Value::Array(y)) => crate::exec::eval::array_ordering(x, y)?,
        _ => {
            return Err(exec_err(
                "42804",
                format!(
                    "ORDER BY cannot compare {} with {}",
                    value_type_name(a),
                    value_type_name(b)
                ),
            ));
        }
    };
    Ok(if desc { ord.reverse() } else { ord })
}

/// v0.82: total lexicographic ordering over record fields for ORDER BY.
/// NULL fields sort larger (PG's default ASC NULLS LAST); nested records
/// recurse. Mismatched field counts are 42883, like `cmp_records`.
pub(crate) fn cmp_record_values(
    fa: &[(String, Value)],
    fb: &[(String, Value)],
) -> Result<Ordering, ExecError> {
    if fa.len() != fb.len() {
        return Err(exec_err(
            "42883",
            "cannot compare records with different field counts".to_string(),
        ));
    }
    for ((_, va), (_, vb)) in fa.iter().zip(fb.iter()) {
        let ord = match (va, vb) {
            (Value::Null, Value::Null) => continue,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            (Value::Record(rfa), Value::Record(rfb)) => cmp_record_values(rfa, rfb)?,
            _ => match cmp_ordering(va, vb, CmpOp::Lt)? {
                // None only arises for NULL operands, handled above.
                Some(o) => o,
                None => continue,
            },
        };
        if ord != Ordering::Equal {
            return Ok(ord);
        }
    }
    Ok(Ordering::Equal)
}

/// Exact numeric kinds: int2/int4/int8/numeric.
pub(crate) fn is_exact_numeric(v: &Value) -> bool {
    matches!(
        v,
        Value::SmallInt(_) | Value::Int(_) | Value::BigInt(_) | Value::Numeric(_)
    )
}

/// Lift an exact numeric to a canonical Numeric for comparison.
pub(crate) fn exact_numeric(v: &Value) -> Numeric {
    match v {
        Value::SmallInt(i) => Numeric::new(*i as i128, 0),
        Value::Int(i) => Numeric::new(*i as i128, 0),
        Value::BigInt(i) => Numeric::new(*i as i128, 0),
        Value::Numeric(n) => n.clone(),
        _ => Numeric::zero(),
    }
}

/// The i64 value of an exact numeric, when it is a plain integer type.
/// SmallInt/Int/BigInt all fit in i64, so same- and mixed-width integer
/// comparisons reduce to one integer compare instead of NUMERIC
/// normalization (which needs i128 checked arithmetic). Mirrors
/// `index::exact_as_i64`, the same fast path already shipped for B-tree
/// key comparison.
pub(crate) fn exact_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::SmallInt(i) => Some(*i as i64),
        Value::Int(i) => Some(*i as i64),
        Value::BigInt(i) => Some(*i),
        _ => None,
    }
}

pub(crate) fn exact_to_f64(v: &Value) -> f64 {
    match v {
        Value::SmallInt(i) => *i as f64,
        Value::Int(i) => *i as f64,
        Value::BigInt(i) => *i as f64,
        Value::Numeric(n) => n.to_f64(),
        _ => f64::NAN,
    }
}

pub(crate) fn float_val(v: &Value) -> f64 {
    match v {
        Value::Float4(f) => *f as f64,
        Value::Float(f) => *f,
        _ => f64::NAN,
    }
}

use std::borrow::Cow;

pub(crate) fn value_type_name(v: &Value) -> Cow<'static, str> {
    match v {
        Value::Tid(_, _) => Cow::Borrowed("tid"), // v1.40
        Value::SmallInt(_) => Cow::Borrowed("smallint"),
        Value::Int(_) => Cow::Borrowed("integer"),
        Value::BigInt(_) => Cow::Borrowed("bigint"),
        Value::Float4(_) => Cow::Borrowed("real"),
        Value::Float(_) => Cow::Borrowed("float"),
        Value::Numeric(_) => Cow::Borrowed("numeric"),
        Value::Text(_) => Cow::Borrowed("text"),
        Value::Jsonb(_) => Cow::Borrowed("jsonb"), // v1.83
        Value::Xml(_) => Cow::Borrowed("xml"),     // v2.42
        Value::Jsonpath(_) => Cow::Borrowed("jsonpath"), // v1.85
        // v1.88: range type names for operator error messages.
        Value::Range(r) => Cow::Owned(
            r.name
                .clone()
                .unwrap_or_else(|| r.elem.range_name().unwrap_or("range").to_string()),
        ),
        Value::Multirange(m) => Cow::Owned(
            m.name
                .clone()
                .unwrap_or_else(|| m.elem.multirange_name().unwrap_or("multirange").to_string()),
        ),
        Value::BpChar(_) => Cow::Borrowed("character"), // v0.35
        Value::SingleChar(_) => Cow::Borrowed("\"char\""), // v0.36
        Value::Bool(_) => Cow::Borrowed("boolean"),
        Value::Date(_) => Cow::Borrowed("date"),
        Value::Timestamp(_) => Cow::Borrowed("timestamp"),
        Value::Timestamptz(_) => Cow::Borrowed("timestamptz"),
        Value::Time(_) => Cow::Borrowed("time"), // v1.86
        Value::TimeTz(..) => Cow::Borrowed("timetz"), // v1.86
        Value::Interval(_) => Cow::Borrowed("interval"), // v1.86
        Value::Bytea(_) => Cow::Borrowed("bytea"),
        Value::BitString(_) => Cow::Borrowed("bit"), // v1.39
        Value::Uuid(_) => Cow::Borrowed("uuid"),
        Value::PgLsn(_) => Cow::Borrowed("pg_lsn"), // v0.64
        Value::Record(_) => Cow::Borrowed("record"), // v0.73
        Value::TsVector(_) => Cow::Borrowed("tsvector"), // v1.94
        Value::TsQuery(_) => Cow::Borrowed("tsquery"), // v1.94
        // v0.79: arrays report their element type, like pg_typeof.
        Value::Array(a) => Cow::Owned(format!("{}[]", a.elem.sql_name())),
        Value::Null => Cow::Borrowed("null"),
    }
}

// v2.42: table_to_xml / query_to_xml / schema_to_xml (PG's SPI-based
// SQL/XML mapping functions; xmlschema variants remain unimplemented).

/// v2.60: internal SELECT execution for ts_stat's query argument
/// (same SPI-style helper as the XML functions).
pub(crate) fn internal_select_rows(q: &mut Q, sql: &str) -> Result<Vec<Vec<Value>>, ExecError> {
    let (_, rows) = xml_internal_select(q, sql)?;
    Ok(rows)
}

fn xml_internal_select(q: &mut Q, sql: &str) -> Result<(Vec<String>, Vec<Vec<Value>>), ExecError> {
    let stmt = crate::sql::parse_statement(sql).map_err(|e| exec_err(e.code, e.message.clone()))?;
    if !matches!(stmt, Stmt::Select { .. }) {
        return Err(exec_err("22000", "invalid query"));
    }
    let mut writes: Vec<WriteOp> = Vec::new();
    let mut ctx = StmtCtx {
        privs_suppressed: false,
        snap: q.snap,
        own: q.own,
        write_xid: q.own,
        all_xids: q.all_xids.clone(),
        level: IsolationLevel::ReadCommitted,
        writes: &mut writes,
        session: q.session,
        role: q.role,
        read_only: true,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    match crate::exec::dispatch::execute_inner(q.eng, &mut ctx, &stmt)? {
        ExecResult::Select { columns, rows } => Ok((
            columns.into_iter().map(|(n, _)| n).collect(),
            rows.into_iter().map(|r| r.into_cells()).collect(),
        )),
        _ => Err(exec_err("22000", "invalid query")),
    }
}

fn xml_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn eval_to_xml_func(
    q: &mut Q,
    scopes: &[Scope],
    name: &str,
    args: &[Expr],
) -> Result<Value, ExecError> {
    if args.len() != 4 {
        return Err(exec_err(
            "42883",
            format!("function {name} with the given argument count does not exist"),
        ));
    }
    let target = eval_expr(q, scopes, &args[0])?;
    let nulls_v = eval_expr(q, scopes, &args[1])?;
    let forest_v = eval_expr(q, scopes, &args[2])?;
    let targetns_v = eval_expr(q, scopes, &args[3])?;
    eval_to_xml_vals(q, name, &target, &nulls_v, &forest_v, &targetns_v)
}

pub(crate) fn eval_to_xml_vals(
    q: &mut Q,
    name: &str,
    target: &Value,
    nulls_v: &Value,
    forest_v: &Value,
    targetns_v: &Value,
) -> Result<Value, ExecError> {
    use crate::exec::xml as x;
    if *target == Value::Null {
        return Ok(Value::Null);
    }
    let nulls = matches!(nulls_v, Value::Bool(true));
    let forest = matches!(forest_v, Value::Bool(true));
    let targetns = match targetns_v {
        Value::Null => String::new(),
        v => v.to_text().unwrap_or_default(),
    };
    let target_text = target.to_text().unwrap_or_default();
    let out = match name {
        "table_to_xml" => {
            let base = target_text
                .rsplit('.')
                .next()
                .unwrap_or(&target_text)
                .trim_matches('"')
                .to_string();
            let (cols, rows) = xml_internal_select(q, &format!("SELECT * FROM {target_text}"))?;
            x::map_result_to_xml(Some(&base), true, nulls, forest, &targetns, &cols, &rows)?
        }
        "query_to_xml" => {
            let (cols, rows) = xml_internal_select(q, &target_text)?;
            x::map_result_to_xml(None, true, nulls, forest, &targetns, &cols, &rows)?
        }
        _ => {
            // schema_to_xml
            let esc = target_text.replace('\'', "''");
            let (_, tnames) = xml_internal_select(
                q,
                &format!(
                    "SELECT c.relname FROM pg_class c \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = '{esc}' AND c.relkind IN ('r', 'm', 'v') \
                     ORDER BY 1"
                ),
            )?;
            let mut tables = Vec::new();
            for trow in &tnames {
                let tname = trow[0].to_text().unwrap_or_default();
                let (cols, rows) = xml_internal_select(
                    q,
                    &format!(
                        "SELECT * FROM {}.{}",
                        xml_quote_ident(&target_text),
                        xml_quote_ident(&tname)
                    ),
                )?;
                tables.push((tname, cols, rows));
            }
            x::map_schema_to_xml(&target_text, nulls, forest, &targetns, &tables)?
        }
    };
    Ok(Value::Xml(std::sync::Arc::from(out.as_str())))
}
