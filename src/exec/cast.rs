// v1.78 mechanical split: moved verbatim from src/exec.rs (41730-43219).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

// ---------------------------------------------------------------------------
// Casts
// ---------------------------------------------------------------------------

pub(crate) fn cast_err(from: &Value, to: &str) -> ExecError {
    exec_err(
        "42846",
        format!("cannot cast type {} to {}", from.type_name(), to),
    )
}

/// Cast a value to an integer kind. Floats and numerics round half away
/// from zero (like Postgres); text must be plain integer syntax.
pub(crate) fn cast_to_int(v: &Value) -> Result<i128, ExecError> {
    match v {
        Value::SmallInt(i) => Ok(*i as i128),
        Value::Int(i) => Ok(*i as i128),
        Value::BigInt(i) => Ok(*i as i128),
        Value::Numeric(n) => {
            let r = n
                .to_i64()
                .ok_or_else(|| exec_err("22003", "numeric out of range"))?;
            Ok(r as i128)
        }
        Value::Float4(f) => float_to_int(*f as f64),
        Value::Float(f) => float_to_int(*f),
        Value::Text(s) => parse_int_text(s),
        Value::Bool(b) => Ok(*b as i128),
        // v0.28: bytea -> integer is width-sensitive (PG's bytea_int2/int4/
        // int8 reinterpret the bytes at the target width), so it is handled
        // per-target in eval_cast via cast_bytea_to_int, not here.
        other => Err(cast_err(other, "integer")),
    }
}

/// v0.28: bytea -> integer cast, following PG 18+ (present in PG 19).
/// The bytes are the two's complement representation of the integer, most
/// significant byte first. Fewer bytes than the target width are fine
/// (empty -> 0); more bytes than the width is 22003 "<type> out of range".
/// The accumulated bits are reinterpreted as signed *at the target width*,
/// so e.g. '\xFF'::bytea::int2 is 255 while '\x8000'::bytea::int2 is -32768.
pub(crate) fn cast_bytea_to_int(
    b: &[u8],
    width: usize,
    type_name: &str,
) -> Result<i128, ExecError> {
    if b.len() > width {
        return Err(exec_err("22003", format!("{} out of range", type_name)));
    }
    let mut v: u64 = 0;
    for &byte in b {
        v = (v << 8) | u64::from(byte);
    }
    Ok(match width {
        2 => i128::from((v as u16) as i16),
        4 => i128::from((v as u32) as i32),
        _ => i128::from(v as i64),
    })
}

/// v1.39: PG19 `bittoint4` (varbit.c): the bytes assemble big-endian,
/// the padding bits at the end shift out (VARBITPAD), and the result
/// reinterprets as int32. bitlen > 32 is 22003 "integer out of range".
pub(crate) fn bit_to_int4(bs: &BitString) -> Result<i32, ExecError> {
    if bs.bitlen > 32 {
        return Err(exec_err("22003", "integer out of range"));
    }
    let mut v: u32 = 0;
    for &byte in &bs.bytes {
        v = (v << 8) | u32::from(byte);
    }
    let pad = (bs.bytes.len() * 8).saturating_sub(bs.bitlen as usize) as u32;
    v >>= pad;
    Ok(v as i32)
}

/// v1.39: PG19 `bittoint8` (varbit.c): same shape as `bit_to_int4` for
/// 64 bits; bitlen > 64 is 22003 "bigint out of range".
pub(crate) fn bit_to_int8(bs: &BitString) -> Result<i64, ExecError> {
    if bs.bitlen > 64 {
        return Err(exec_err("22003", "bigint out of range"));
    }
    let mut v: u64 = 0;
    for &byte in &bs.bytes {
        v = (v << 8) | u64::from(byte);
    }
    let pad = (bs.bytes.len() * 8).saturating_sub(bs.bitlen as usize) as u32;
    v >>= pad;
    Ok(v as i64)
}

pub(crate) fn float_to_int(f: f64) -> Result<i128, ExecError> {
    if !f.is_finite() {
        return Err(exec_err("22003", "integer out of range"));
    }
    // v0.25: PG rounds half to even (banker's rounding): 2.5 -> 2, 3.5 -> 4.
    let r = f.round_ties_even();
    if r < i128::MIN as f64 || r > i128::MAX as f64 {
        return Err(exec_err("22003", "integer out of range"));
    }
    Ok(r as i128)
}

/// Postgres integer input (v0.25): optional sign, optional `0b`/`0o`/`0x`
/// base prefix (PG 16+), digits with `_` separators between digits
/// (PG 16+), surrounding whitespace. Anything else (decimal points,
/// exponents, bad prefixes) is 22P02; overflow of i128 is 22003 (the
/// caller narrows to int2/int4/int8 with its own range error).
pub(crate) fn parse_int_text(s: &str) -> Result<i128, ExecError> {
    let t = s.trim();
    let after_sign = t.strip_prefix('+').unwrap_or(t);
    let (neg, digits) = match after_sign.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, after_sign),
    };
    // v0.25: base prefix. Underscores may appear between digits; PG
    // also allows one right after the prefix (`0b_101`). A bare prefix
    // or a stray/doubled/trailing underscore is 22P02.
    let (base, mut digits) = if let Some(d) = digits
        .strip_prefix("0b")
        .or_else(|| digits.strip_prefix("0B"))
    {
        (2u32, d)
    } else if let Some(d) = digits
        .strip_prefix("0o")
        .or_else(|| digits.strip_prefix("0O"))
    {
        (8u32, d)
    } else if let Some(d) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        (16u32, d)
    } else {
        (10u32, digits)
    };
    let had_prefix = base != 10;
    // PG allows a single underscore immediately after the base prefix.
    if had_prefix && digits.starts_with('_') {
        digits = &digits[1..];
    }
    let digit_ok = |c: u8| match base {
        2 => c == b'0' || c == b'1',
        8 => c.is_ascii_digit() && c < b'8',
        16 => c.is_ascii_hexdigit(),
        _ => c.is_ascii_digit(),
    };
    // Validate: at least one digit; underscores only between digits
    // (no leading, trailing, or doubled underscores).
    let mut saw_digit = false;
    let mut need_digit = true; // leading underscore rejected
    for &c in digits.as_bytes() {
        if c == b'_' {
            if need_digit {
                return Err(int_syntax_err(s));
            }
            need_digit = true;
        } else if digit_ok(c) {
            saw_digit = true;
            need_digit = false;
        } else {
            return Err(int_syntax_err(s));
        }
    }
    if !saw_digit || need_digit {
        return Err(int_syntax_err(s));
    }
    let mut r: i128 = 0;
    for &c in digits.as_bytes() {
        if c == b'_' {
            continue;
        }
        let d = (c as char).to_digit(base).unwrap() as i128;
        r = r
            .checked_mul(base as i128)
            .and_then(|r| r.checked_add(d))
            .ok_or_else(|| exec_err("22003", "value overflows integer"))?;
    }
    if neg {
        r = -r;
    }
    Ok(r)
}

/// 22P02 for a bad integer literal, PG-style message.
pub(crate) fn int_syntax_err(s: &str) -> ExecError {
    exec_err(
        "22P02",
        format!("invalid input syntax for type integer: {:?}", s),
    )
}

/// v0.21: does the (trimmed, non-special) float literal's mantissa
/// contain a nonzero digit? Tells genuine zero ("0e-400") apart from
/// underflow ("10e-400").
pub(crate) fn mantissa_has_nonzero_digit(t: &str) -> bool {
    let mantissa = t.split(|c| c == 'e' || c == 'E').next().unwrap_or(t);
    mantissa.bytes().any(|c| c.is_ascii_digit() && c != b'0')
}

/// v0.21: checked float8 input. Rust's `parse::<f64>()` maps "1e999" to
/// infinity and stays silent on underflow; Postgres raises 22003 for
/// both (unless the text is a genuine infinity spelling), and 22P02
/// for unparseable text.
pub(crate) fn parse_f64_checked(s: &str) -> Result<f64, ExecError> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "inf" | "+inf" | "infinity" | "+infinity" => return Ok(f64::INFINITY),
        "-inf" | "-infinity" => return Ok(f64::NEG_INFINITY),
        "nan" | "+nan" | "-nan" => return Ok(f64::NAN),
        _ => {}
    }
    match t.parse::<f64>() {
        Ok(f) => {
            if f.is_infinite() {
                // Genuine infinity spellings returned above, so this is
                // overflow like "1e999".
                return Err(exec_err(
                    "22003",
                    format!("value {:?} is out of range for type double precision", s),
                ));
            }
            if f == 0.0 && mantissa_has_nonzero_digit(t) {
                // Underflow: the text denotes a nonzero value.
                return Err(exec_err(
                    "22003",
                    format!("value {:?} is out of range for type double precision", s),
                ));
            }
            Ok(f)
        }
        Err(_) => Err(exec_err(
            "22P02",
            format!("invalid input syntax for type double precision: {:?}", s),
        )),
    }
}

/// v0.21: checked float4 input — same rules as `parse_f64_checked`,
/// with "real" in the messages.
pub(crate) fn parse_f32_checked(s: &str) -> Result<f32, ExecError> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "inf" | "+inf" | "infinity" | "+infinity" => return Ok(f32::INFINITY),
        "-inf" | "-infinity" => return Ok(f32::NEG_INFINITY),
        "nan" | "+nan" | "-nan" => return Ok(f32::NAN),
        _ => {}
    }
    match t.parse::<f32>() {
        Ok(f) => {
            if f.is_infinite() {
                return Err(exec_err(
                    "22003",
                    format!("value {:?} is out of range for type real", s),
                ));
            }
            if f == 0.0 && mantissa_has_nonzero_digit(t) {
                return Err(exec_err(
                    "22003",
                    format!("value {:?} is out of range for type real", s),
                ));
            }
            Ok(f)
        }
        Err(_) => Err(exec_err(
            "22P02",
            format!("invalid input syntax for type real: {:?}", s),
        )),
    }
}

/// v0.21: narrow an f64 to f32 for casts to real. NaN/±Infinity pass
/// through; overflow is 22003; underflow to 0/subnormal is allowed.
pub(crate) fn narrow_to_f32(f: f64) -> Result<f32, ExecError> {
    if f.is_nan() {
        return Ok(f32::NAN);
    }
    if f.is_infinite() {
        return Ok(if f > 0.0 {
            f32::INFINITY
        } else {
            f32::NEG_INFINITY
        });
    }
    if f.abs() > f32::MAX as f64 {
        return Err(exec_err("22003", "value out of range for type real"));
    }
    Ok(f as f32)
}

pub(crate) fn cast_to_f64(v: &Value) -> Result<f64, ExecError> {
    match v {
        Value::SmallInt(i) => Ok(*i as f64),
        Value::Int(i) => Ok(*i as f64),
        Value::BigInt(i) => Ok(*i as f64),
        Value::Numeric(n) => Ok(n.to_f64()),
        Value::Float4(f) => Ok(*f as f64),
        Value::Float(f) => Ok(*f),
        Value::Bool(b) => Ok(*b as i32 as f64),
        // v0.21: text goes through the checked float8 parser.
        Value::Text(s) => parse_f64_checked(s),
        other => Err(cast_err(other, "double precision")),
    }
}

pub(crate) fn cast_to_numeric(v: &Value) -> Result<Numeric, ExecError> {
    match v {
        Value::SmallInt(i) => Ok(Numeric::new(*i as i128, 0)),
        Value::Int(i) => Ok(Numeric::new(*i as i128, 0)),
        Value::BigInt(i) => Ok(Numeric::new(*i as i128, 0)),
        Value::Numeric(n) => Ok(n.clone()),
        Value::Float4(f) => Numeric::from_f32(*f)
            .map_err(|_| exec_err("22003", "value out of range for type numeric")),
        Value::Float(f) => Numeric::from_f64(*f)
            .map_err(|_| exec_err("22003", "value out of range for type numeric")),
        Value::Bool(b) => Ok(Numeric::new(*b as i128, 0)),
        Value::Text(s) => match Numeric::parse(s) {
            Ok(n) => Ok(n),
            Err(crate::storage::NumericParseError::Syntax) => Err(exec_err(
                "22P02",
                format!("invalid input syntax for type numeric: {:?}", s),
            )),
            Err(crate::storage::NumericParseError::Overflow) => {
                Err(exec_err("22003", "value overflows numeric"))
            }
        },
        other => Err(cast_err(other, "numeric")),
    }
}

pub(crate) fn cast_to_bool(v: &Value) -> Result<bool, ExecError> {
    match v {
        Value::Bool(b) => Ok(*b),
        // v0.14: PostgreSQL boolean input accepts unambiguous prefixes of
        // true/false/yes/no/on/off (e.g. 'of' -> false, 'tru' -> true);
        // a bare 'o' is ambiguous (on/off) and rejected, like PG.
        Value::Text(s) => {
            let l = s.trim().to_ascii_lowercase();
            let parsed = match l.chars().next() {
                Some('t') if "true".starts_with(l.as_str()) => Some(true),
                Some('f') if "false".starts_with(l.as_str()) => Some(false),
                Some('y') if "yes".starts_with(l.as_str()) => Some(true),
                Some('n') if "no".starts_with(l.as_str()) => Some(false),
                Some('o') => {
                    let on = "on".starts_with(l.as_str());
                    let off = "off".starts_with(l.as_str());
                    match (on, off) {
                        (true, false) => Some(true),
                        (false, true) => Some(false),
                        _ => None, // ambiguous ('o') or invalid
                    }
                }
                Some('1') if l.len() == 1 => Some(true),
                Some('0') if l.len() == 1 => Some(false),
                _ => None,
            };
            parsed.ok_or_else(|| {
                exec_err(
                    "22P02",
                    format!("invalid input syntax for type boolean: {:?}", s),
                )
            })
        }
        // v0.14: PostgreSQL casts integers to boolean (0 -> false, else true).
        Value::SmallInt(i) => Ok(*i != 0),
        Value::Int(i) => Ok(*i != 0),
        Value::BigInt(i) => Ok(*i != 0),
        other => Err(cast_err(other, "boolean")),
    }
}

/// Text rendering for casts and `||`: like the wire format, except
/// booleans render as `true`/`false` (Postgres cast output).
/// Text format of one value for a SQL cast, as an owned `String`. Hot
/// paths use `text_value_of` instead, which does not make a `String`.
pub(crate) fn value_to_text_cast(v: &Value) -> String {
    let mut out = String::new();
    write_text_cast(v, &mut out);
    out
}

/// Largest scratch buffer to keep. One very long text must not hold
/// memory for the life of the connection thread.
pub(crate) const TEXT_CAST_BUF_MAX: usize = 64 * 1024;

thread_local! {
    /// Scratch buffer for text casts. It keeps its capacity between
    /// calls, so a cast that runs for each row allocates only the
    /// `Arc<str>`.
    pub(crate) static TEXT_CAST_BUF: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

/// Write one value in its text format into `out`. `Bool` writes
/// `true`/`false`, like a SQL cast; the wire format writes `t`/`f`.
pub(crate) fn write_text_cast(v: &Value, out: &mut String) {
    use std::fmt::Write;
    match v {
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::SmallInt(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Int(i) | Value::BigInt(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Text(t) => out.push_str(t),
        // v0.35: PG's text(bpchar) strips trailing spaces (rtrim1).
        Value::BpChar(s) => out.push_str(crate::storage::rtrim_spaces(s)),
        other => {
            if let Some(t) = other.to_text() {
                out.push_str(&t);
            }
        }
    }
}

/// Build a `Value::Text` from the text format of every value in `parts`.
/// The scratch buffer keeps one allocation per call, not one per part.
/// `write_text_cast` never calls this function, so the borrow is safe.
pub(crate) fn text_value_of(parts: &[&Value]) -> Value {
    TEXT_CAST_BUF.with(|buf| {
        let mut buf = buf.borrow_mut();
        buf.clear();
        for v in parts {
            write_text_cast(v, &mut buf);
        }
        let out = Value::text(buf.as_str());
        if buf.capacity() > TEXT_CAST_BUF_MAX {
            *buf = String::new();
        }
        out
    })
}

/// v0.43: parse a `numeric(p)` / `numeric(p,s)` typmod for the pg_input_*
/// family, returning `(precision, scale)`. `None` = malformed (PG raises
/// 22023 here; the engine's pg_input_is_valid has historically reported
/// malformed typmods as false, and pg_input_error_info mirrors that as a
/// soft `invalid type modifier` row).
pub(crate) fn parse_numeric_typmod(t: &str) -> Option<(i32, i32)> {
    let open = t.find('(')?;
    let close = t.rfind(')')?;
    if close != t.len() - 1 {
        return None;
    }
    let args = &t[open + 1..close];
    let mut parts = args.split(',');
    let precision: i32 = parts.next()?.trim().parse().ok()?;
    let scale: i32 = match parts.next() {
        Some(s) => s.trim().parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    // PG19 numeric typmod bounds: 1..=1000 for precision; scale may be
    // negative (down to -1000), per make_numeric_typmod's
    // "scale is constrained to the range [-1000, 1000]".
    if !(1..=1000).contains(&precision) || !(-1000..=1000).contains(&scale) {
        return None;
    }
    Some((precision, scale))
}

/// v0.43: integer digits of a scale-rounded `Numeric`: value =
/// unscaled * 10^-scale. `None` only if 10^scale overflows i128, which
/// cannot happen for a parsed value at a legal scale.
pub(crate) fn numeric_integer_digits(rounded: &crate::storage::Numeric) -> Option<i32> {
    // v0.63: big-mantissa aware via the exact digit count.
    if rounded.is_big() {
        let mag = rounded.mag();
        let d = mag.decimal_digits() as i64 - rounded.scale as i64;
        return Some(d.max(1) as i32);
    }
    let divisor = 10i128.checked_pow(rounded.scale as u32)?;
    let int_part = rounded.unscaled.abs() / divisor;
    if int_part == 0 {
        return Some(1);
    }
    let mut d = 0;
    let mut v = int_part;
    while v > 0 {
        d += 1;
        v /= 10;
    }
    Some(d)
}

/// v0.43: a "soft" input error, PG19 misc.c `ErrorSaveContext` style: the
/// PG-exact primary message, optional detail/hint, and the 5-char SQLSTATE
/// from the type's input function.
pub(crate) struct PgInputError {
    pub(crate) message: String,
    pub(crate) detail: Option<String>,
    pub(crate) hint: Option<String>,
    pub(crate) code: &'static str,
}

impl PgInputError {
    pub(crate) fn soft(code: &'static str, message: impl Into<String>) -> Self {
        PgInputError {
            message: message.into(),
            detail: None,
            hint: None,
            code,
        }
    }
}

/// v0.43: how `pg_input_validate` failed. `Soft` is the input function's
/// soft error (pg_input_is_valid reports false; pg_input_error_info
/// returns it as a row). `Hard` is raised outside the soft-error context
/// and propagates: unknown type name -> 42883 (the engine's v0.29
/// choice), malformed character typmod -> 22023 (v0.35).
pub(crate) enum PgInputFailure {
    Soft(PgInputError),
    Hard(ExecError),
}

impl From<ExecError> for PgInputFailure {
    fn from(e: ExecError) -> Self {
        PgInputFailure::Hard(e)
    }
}

/// v0.43: integer-family input validation with PG-exact soft errors (PG19
/// int.c: `invalid input syntax for type %s: "%s"` / 22P02 vs `value "%s"
/// is out of range for type %s` / 22003). `pgname` is the PG type name
/// (smallint/integer/bigint); `bits` selects the range check.
pub(crate) fn pg_input_validate_int(
    input: &str,
    pgname: &str,
    bits: u32,
) -> Result<(), PgInputFailure> {
    let range_err = || {
        PgInputFailure::Soft(PgInputError::soft(
            "22003",
            format!("value {input:?} is out of range for type {pgname}"),
        ))
    };
    let v = match parse_int_text(input) {
        Ok(v) => v,
        Err(e) if e.code == "22P02" => {
            return Err(PgInputFailure::Soft(PgInputError::soft(
                "22P02",
                format!("invalid input syntax for type {pgname}: {input:?}"),
            )));
        }
        // v0.25's i128 overflow ("value overflows integer") is out of
        // range for every int width, like PG's ERANGE path.
        Err(_) => return Err(range_err()),
    };
    let in_range = match bits {
        16 => i16::try_from(v).is_ok(),
        32 => i32::try_from(v).is_ok(),
        _ => i64::try_from(v).is_ok(),
    };
    if in_range { Ok(()) } else { Err(range_err()) }
}

/// v0.43: int2vector validation (PG19 int.c int2vectorin):
/// whitespace-separated int2s; element errors name the element type
/// ("smallint") and quote the failing element. The empty string is a
/// valid empty vector, like PG (this also corrects pg_input_is_valid,
/// which previously rejected it).
pub(crate) fn pg_input_validate_int2vector(input: &str) -> Result<(), PgInputFailure> {
    for elem in input.split_whitespace() {
        let range_err = || {
            PgInputFailure::Soft(PgInputError::soft(
                "22003",
                format!("value {elem:?} is out of range for type smallint"),
            ))
        };
        match parse_int_text(elem) {
            Ok(v) => {
                if i16::try_from(v).is_err() {
                    return Err(range_err());
                }
            }
            Err(e) if e.code == "22P02" => {
                return Err(PgInputFailure::Soft(PgInputError::soft(
                    "22P02",
                    format!("invalid input syntax for type smallint: {elem:?}"),
                )));
            }
            Err(_) => return Err(range_err()),
        }
    }
    Ok(())
}

/// v0.43: `numeric(p[,s])` / `decimal(p[,s])` validation with PG-exact soft
/// errors (PG19 numeric.c apply_typmod / apply_typmod_special):
/// `numeric field overflow` / 22003, with the `must round to an absolute
/// value less than 10^N` detail (N = precision - scale; "1" when N = 0),
/// or `cannot hold an infinite value` for infinities. NaN is valid for any
/// typmod, like PG. A malformed typmod is a soft `invalid type modifier`
/// (22023), mirroring pg_input_is_valid's historical false.
pub(crate) fn pg_input_validate_numeric_typmod(input: &str, t: &str) -> Result<(), PgInputFailure> {
    let (precision, scale) = match parse_numeric_typmod(t) {
        Some(ps) => ps,
        None => {
            return Err(PgInputFailure::Soft(PgInputError::soft(
                "22023",
                "invalid type modifier",
            )));
        }
    };
    let maxdigits = precision - scale;
    let bound = if maxdigits == 0 {
        "1".to_string()
    } else {
        format!("10^{maxdigits}")
    };
    let field_overflow = |detail: String| {
        PgInputFailure::Soft(PgInputError {
            message: "numeric field overflow".to_string(),
            detail: Some(detail),
            hint: None,
            code: "22003",
        })
    };
    let n = match crate::storage::Numeric::parse(input) {
        Ok(n) => n,
        Err(crate::storage::NumericParseError::Syntax) => {
            return Err(PgInputFailure::Soft(PgInputError::soft(
                "22P02",
                format!("invalid input syntax for type numeric: {input:?}"),
            )));
        }
        Err(crate::storage::NumericParseError::Overflow) => {
            return Err(PgInputFailure::Soft(PgInputError::soft(
                "22003",
                "value overflows numeric format",
            )));
        }
    };
    if n.is_nan() {
        return Ok(());
    }
    if n.is_special() {
        return Err(field_overflow(format!(
            "A field with precision {precision}, scale {scale} cannot hold an infinite value."
        )));
    }
    let int_digits = n
        .round_to(scale)
        .and_then(|r| numeric_integer_digits(&r))
        // Unreachable for parsed values at a legal scale; an
        // astronomically large value cannot fit the typmod anyway.
        .ok_or_else(|| {
            field_overflow(format!(
                "A field with precision {precision}, scale {scale} must round to an absolute value less than {bound}."
            ))
        })?;
    if int_digits + scale > precision {
        return Err(field_overflow(format!(
            "A field with precision {precision}, scale {scale} must round to an absolute value less than {bound}."
        )));
    }
    Ok(())
}

/// v1.87: map a crate datetime parser error onto PG's `pg_input`
/// error for the type (PG19 datetime_in / DecodeDateTime error
/// selection). `pgname` is the display name used in PG messages
/// ("date", "timestamp", "timestamp with time zone", "time",
/// "time with time zone", "interval").
fn pg_input_datetime_err(input: &str, pgname: &str, e: String) -> PgInputFailure {
    let soft = |code: &'static str, message: String| {
        PgInputFailure::Soft(PgInputError::soft(code, message))
    };
    // Zone recognition failures: PG lowercases the zone name in the
    // message and uses 22023 (ERRCODE_INVALID_PARAMETER_VALUE via
    // SelectTimeZone / check_timezone).
    if e.contains("not recognized") {
        if let Some(z) = e.split('"').nth(1) {
            return soft(
                "22023",
                format!("time zone \"{}\" not recognized", z.to_ascii_lowercase()),
            );
        }
    }
    if let Some(rest) = e.strip_prefix("date/time field value out of range:") {
        let _ = rest;
        // PG distinguishes a structurally valid ISO date whose year is
        // beyond the type's range: `<type> out of range: "<input>"`.
        if let Some(msg) = datetime_year_out_of_range(input, pgname) {
            return soft("22008", msg);
        }
        return soft("22008", e);
    }
    if e == "timestamp out of range" || e == "timestamp with time zone out of range" {
        return soft("22008", format!("{pgname} out of range: \"{input}\""));
    }
    if e == "interval out of range" {
        return soft("22008", e);
    }
    if e.starts_with("invalid input syntax for type") {
        return soft("22007", e);
    }
    if e.contains("out of range") || e.contains("overflow") {
        return soft("22008", e);
    }
    soft(
        "22007",
        format!("invalid input syntax for type {pgname}: \"{input}\""),
    )
}

/// If `input` begins with an ISO date (YYYY-MM-DD) whose fields are
/// individually valid but whose year is outside the PG range for the
/// type, produce PG's `<type> out of range: "<input>"` message.
fn datetime_year_out_of_range(input: &str, pgname: &str) -> Option<String> {
    let s = input.trim();
    let bytes = s.as_bytes();
    let neg = bytes.first() == Some(&b'-');
    let start = if neg { 1 } else { 0 };
    let dash = s[start..].find('-')? + start;
    let year_txt = &s[start..dash];
    if year_txt.is_empty() || !year_txt.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i64 = year_txt.parse().ok()?;
    let year = if neg { -year } else { year };
    let rest = &s[dash + 1..];
    let rb = rest.as_bytes();
    if rb.len() < 5
        || !rb[0].is_ascii_digit()
        || !rb[1].is_ascii_digit()
        || rb[2] != b'-'
        || !rb[3].is_ascii_digit()
        || !rb[4].is_ascii_digit()
    {
        return None;
    }
    let month: i64 = rest[0..2].parse().ok()?;
    let day: i64 = rest[3..5].parse().ok()?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let dim = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ][(month - 1) as usize];
    if day < 1 || day > dim {
        return None;
    }
    let max_year = if pgname == "date" { 5874897 } else { 294276 };
    if year > max_year || year < -4713 {
        return Some(format!("{pgname} out of range: \"{input}\""));
    }
    None
}

/// v1.87: `bit(n)` / `bit varying(n)` arm: parse the typmod (a malformed
/// one is a hard 22023 from the type parser, like the char family).
fn pg_input_bit_typmod(input: &str, t: &str, varying: bool) -> Result<(), PgInputFailure> {
    let bad = || PgInputFailure::Hard(exec_err("22023", "invalid type modifier"));
    let open = t.find('(').ok_or_else(bad)?;
    let close = t.rfind(')').ok_or_else(bad)?;
    if close < open || !t[close + 1..].trim().is_empty() {
        return Err(bad());
    }
    let n: i64 = t[open + 1..close].trim().parse().map_err(|_| bad())?;
    if n < 0 {
        return Err(bad());
    }
    super::pg_input::pg_input_validate_bit(input, Some(n as i32), varying)
}

/// v0.43: shared input-validation core for `pg_input_is_valid` and
/// `pg_input_error_info` (PG19 misc.c `pg_input_is_valid_common`). Runs the
/// type's input function against `input`; `Ok(())` = valid input. The type
/// dispatch mirrors the v0.29/v0.35/v0.42 `pg_input_is_valid` arms exactly
/// so the two functions cannot drift. `fn_name` names the caller for the
/// 42883 unknown-type error.
pub(crate) fn pg_input_validate(
    fn_name: &str,
    input: &str,
    typ: &str,
) -> Result<(), PgInputFailure> {
    // v0.36: PG's one-byte `"char"` type (the quotes are part of the name;
    // like PG it never folds case, so this check runs on the un-lowercased
    // spelling). charin is total: every input is valid.
    if typ.trim() == "\"char\"" {
        return Ok(());
    }
    // Map an input-function ExecError straight into a soft error; the
    // messages below are already PG-exact (bool, bytea, char/varchar).
    let soft = |e: ExecError| {
        PgInputFailure::Soft(PgInputError {
            message: e.message,
            detail: None,
            hint: None,
            code: e.code,
        })
    };
    // v0.43: float overflow drops PG's missing "value " prefix (PG19
    // float.c: `"%s" is out of range for type double precision`); the
    // 22P02 syntax message is already exact.
    let float_err = |e: ExecError, pgname: &str| {
        PgInputFailure::Soft(if e.code == "22003" {
            PgInputError::soft(
                "22003",
                format!("{input:?} is out of range for type {pgname}"),
            )
        } else {
            PgInputError {
                message: e.message,
                detail: None,
                hint: None,
                code: e.code,
            }
        })
    };
    // v1.87: array types — parse the suffix structure once and validate
    // element-wise through the shared array parser in pg_input.rs.
    {
        let parts = super::pg_input::parse_type_name(typ);
        if parts.array_depth > 0 {
            let mut elem = parts.base.clone();
            if let Some(tm) = &parts.typmod {
                elem.push('(');
                elem.push_str(tm);
                elem.push(')');
            }
            for _ in 1..parts.array_depth {
                elem.push_str("[]");
            }
            if parts.base_quoted && parts.base == "char" {
                elem = "\"char\"".to_string();
            }
            return super::pg_input::pg_input_validate_array(fn_name, input, &elem);
        }
    }
    match typ.to_ascii_lowercase().as_str() {
        "bytea" => crate::storage::parse_bytea(input).map(|_| ()).map_err(|e| {
            use crate::storage::ByteaParseError;
            PgInputFailure::Soft(match e {
                ByteaParseError::OddHexDigits => {
                    PgInputError::soft("22023", "invalid hexadecimal data: odd number of digits")
                }
                ByteaParseError::BadHexDigit(c) => {
                    PgInputError::soft("22023", format!("invalid hexadecimal digit: \"{c}\""))
                }
                ByteaParseError::Invalid => {
                    PgInputError::soft("22P02", "invalid input syntax for type bytea")
                }
            })
        }),
        "bool" | "boolean" => cast_to_bool(&Value::text(input)).map(|_| ()).map_err(soft),
        "smallint" | "int2" => pg_input_validate_int(input, "smallint", 16),
        "int" | "integer" | "int4" => pg_input_validate_int(input, "integer", 32),
        "bigint" | "int8" => pg_input_validate_int(input, "bigint", 64),
        "int2vector" => pg_input_validate_int2vector(input),
        "real" | "float4" => parse_f32_checked(input)
            .map(|_| ())
            .map_err(|e| float_err(e, "real")),
        "double precision" | "float8" | "float" => parse_f64_checked(input)
            .map(|_| ())
            .map_err(|e| float_err(e, "double precision")),
        t if t == "numeric" || t == "decimal" => {
            match crate::storage::Numeric::parse(input) {
                Ok(_) => Ok(()),
                Err(crate::storage::NumericParseError::Syntax) => {
                    Err(PgInputFailure::Soft(PgInputError::soft(
                        "22P02",
                        format!("invalid input syntax for type numeric: {input:?}"),
                    )))
                }
                // v0.43: PG19 numeric.c says "value overflows numeric
                // format" (the bare-numeric cast path keeps its
                // historical text; only the soft error is exact).
                Err(crate::storage::NumericParseError::Overflow) => Err(PgInputFailure::Soft(
                    PgInputError::soft("22003", "value overflows numeric format"),
                )),
            }
        }
        t if t.starts_with("numeric(") || t.starts_with("decimal(") => {
            pg_input_validate_numeric_typmod(input, t)
        }
        // v1.86/v1.87: the datetime family validates through the same
        // parsers as the casts; pg_input_datetime_err maps the crate
        // error onto PG's message/code choice (22007 syntax, 22008
        // range, 22023 unknown zone, `<type> out of range`).
        "date" => crate::datetime::parse_date(input)
            .map(|_| ())
            .map_err(|e| pg_input_datetime_err(input, "date", e)),
        "timestamp" | "timestamp without time zone" => crate::datetime::parse_timestamp(input)
            .map(|_| ())
            .map_err(|e| pg_input_datetime_err(input, "timestamp", e)),
        "timestamptz" | "timestamp with time zone" => crate::datetime::parse_timestamptz(input)
            .map(|_| ())
            .map_err(|e| pg_input_datetime_err(input, "timestamp with time zone", e)),
        "time" | "time without time zone" => crate::datetime::parse_time(input)
            .map(|_| ())
            .map_err(|e| pg_input_datetime_err(input, "time", e)),
        "timetz" | "time with time zone" => crate::datetime::parse_timetz(input)
            .map(|_| ())
            .map_err(|e| pg_input_datetime_err(input, "time with time zone", e)),
        "interval" => crate::datetime::parse_interval(input)
            .map(|_| ())
            .map_err(|e| pg_input_datetime_err(input, "interval", e)),
        // v1.87: the remaining builtin families, validated by the
        // dedicated ports in pg_input.rs.
        "text" | "name" => Ok(()),
        "oid" => super::pg_input::pg_input_validate_uint(input, 32, "oid"),
        "oid8" => super::pg_input::pg_input_validate_uint(input, 64, "oid8"),
        "xid" => super::pg_input::pg_input_validate_uint(input, 32, "xid"),
        "xid8" => super::pg_input::pg_input_validate_uint(input, 64, "xid8"),
        "oidvector" => super::pg_input::pg_input_validate_oidvector(input),
        "bit" => super::pg_input::pg_input_validate_bit(input, None, false),
        "bit varying" | "varbit" => super::pg_input::pg_input_validate_bit(input, None, true),
        t if t.starts_with("bit(") => pg_input_bit_typmod(input, t, false),
        t if t.starts_with("bit varying(") || t.starts_with("varbit(") => {
            pg_input_bit_typmod(input, t, true)
        }
        "point" | "box" | "circle" | "line" | "lseg" | "path" | "polygon" => {
            let name = typ.to_ascii_lowercase();
            super::pg_input::pg_input_validate_geometry(input, name.trim())
        }
        "inet" => super::pg_input::pg_input_validate_network(input, false),
        "cidr" => super::pg_input::pg_input_validate_network(input, true),
        "macaddr" => super::pg_input::pg_input_validate_macaddr(input, false),
        "macaddr8" => super::pg_input::pg_input_validate_macaddr(input, true),
        "money" => super::pg_input::pg_input_validate_money(input),
        "uuid" => super::pg_input::pg_input_validate_uuid(input),
        "tid" => super::pg_input::pg_input_validate_tid(input),
        "pg_lsn" => super::pg_input::pg_input_validate_pg_lsn(input),
        "pg_snapshot" | "txid_snapshot" => super::pg_input::pg_input_validate_pg_snapshot(input),
        "json" => super::pg_input::pg_input_validate_json(input, false),
        "jsonb" => super::pg_input::pg_input_validate_json(input, true),
        "jsonpath" => super::pg_input::pg_input_validate_jsonpath(input),
        "xml" => super::pg_input::pg_input_validate_xml(input),
        "tsvector" => super::pg_input::pg_input_validate_tsvector(input),
        "tsquery" => super::pg_input::pg_input_validate_tsquery(input),
        "pg_ndistinct" => super::pg_input::pg_input_validate_ndistinct(input),
        "pg_dependencies" => super::pg_input::pg_input_validate_dependencies(input),
        "int4range" => super::pg_input::pg_input_validate_range(
            fn_name,
            input,
            super::pg_input::RangeKind::Int4,
        ),
        "int8range" => super::pg_input::pg_input_validate_range(
            fn_name,
            input,
            super::pg_input::RangeKind::Int8,
        ),
        "daterange" => super::pg_input::pg_input_validate_range(
            fn_name,
            input,
            super::pg_input::RangeKind::Date,
        ),
        "numrange" => super::pg_input::pg_input_validate_range(
            fn_name,
            input,
            super::pg_input::RangeKind::Num,
        ),
        "tsrange" => {
            super::pg_input::pg_input_validate_range(fn_name, input, super::pg_input::RangeKind::Ts)
        }
        "tstzrange" => super::pg_input::pg_input_validate_range(
            fn_name,
            input,
            super::pg_input::RangeKind::Tstz,
        ),
        "int4multirange" => super::pg_input::pg_input_validate_multirange(
            fn_name,
            input,
            super::pg_input::RangeKind::Int4,
        ),
        "int8multirange" => super::pg_input::pg_input_validate_multirange(
            fn_name,
            input,
            super::pg_input::RangeKind::Int8,
        ),
        "datemultirange" => super::pg_input::pg_input_validate_multirange(
            fn_name,
            input,
            super::pg_input::RangeKind::Date,
        ),
        "nummultirange" => super::pg_input::pg_input_validate_multirange(
            fn_name,
            input,
            super::pg_input::RangeKind::Num,
        ),
        "tsmultirange" => super::pg_input::pg_input_validate_multirange(
            fn_name,
            input,
            super::pg_input::RangeKind::Ts,
        ),
        "tstzmultirange" => super::pg_input::pg_input_validate_multirange(
            fn_name,
            input,
            super::pg_input::RangeKind::Tstz,
        ),
        // v0.35: character types with typmod, via the same blank-tolerant
        // input coercion as INSERT. A malformed typmod is 22023, like PG's
        // type parser (hard error, via `?`).
        t => match parse_char_type_arg(t)? {
            Some((is_char, n)) => {
                let label = if is_char {
                    "character"
                } else {
                    "character varying"
                };
                coerce_char_len(input, n, false, is_char, label)
                    .map(|_| ())
                    .map_err(soft)
            }
            None => Err(PgInputFailure::Hard(exec_err(
                "42883",
                format!("function {fn_name}(unknown, {typ}) does not exist"),
            ))),
        },
    }
}

/// v0.35: parse a `pg_input_is_valid` type argument naming a character
/// type, returning `(is_char, typmod)`. `None` = not a character type.
/// A malformed typmod is 22023, like PG's type parser. Bare `char`
/// means `char(1)`; bare `bpchar`/`varchar` carry no typmod.
pub(crate) fn parse_char_type_arg(t: &str) -> Result<Option<(bool, Option<i32>)>, ExecError> {
    let t = t.trim();
    let (base, n) = match t.find('(') {
        None => (t, None),
        Some(i) => {
            let base = t[..i].trim();
            let rest = &t[i + 1..];
            let bad = || exec_err("22023", "invalid type modifier");
            let end = rest.find(')').ok_or_else(bad)?;
            if !rest[end + 1..].trim().is_empty() {
                return Err(bad());
            }
            let num: i64 = rest[..end].trim().parse().map_err(|_| bad())?;
            if !(1..=10_485_760).contains(&num) {
                return Err(bad());
            }
            (base, Some(num as i32))
        }
    };
    let base_lc = base.to_ascii_lowercase();
    let is_char = match base_lc.as_str() {
        "char" | "character" | "bpchar" => true,
        "varchar" | "character varying" => false,
        _ => return Ok(None),
    };
    let n = match (base_lc.as_str(), n) {
        ("char" | "character", None) => Some(1),
        _ => n,
    };
    Ok(Some((is_char, n)))
}

/// v0.35: PG19 varchar.c length coercion (`bpchar()` / `varchar()`).
///
/// `s` is the source string (already rtrimmed when the source is bpchar
/// and the target is varchar/text, per PG's `text(bpchar)` = rtrim1).
/// `n` is the typmod (None = unlimited); `is_explicit` selects CAST
/// semantics (silent truncation of any excess) vs assignment/input
/// semantics (excess must be all spaces, else 22001); `pad` blank-pads to
/// `n` (bpchar only). Lengths count Unicode characters, like PG.
///
/// Returns the coerced string (unpadded for varchar).
pub(crate) fn coerce_char_len(
    s: &str,
    n: Option<i32>,
    is_explicit: bool,
    pad: bool,
    type_label: &str,
) -> Result<String, ExecError> {
    let Some(n) = n else {
        return Ok(s.to_string());
    };
    let n = n as usize;
    let char_count = s.chars().count();
    if char_count <= n {
        if pad && char_count < n {
            let mut out = String::with_capacity(s.len() + (n - char_count));
            out.push_str(s);
            for _ in char_count..n {
                out.push(' ');
            }
            return Ok(out);
        }
        return Ok(s.to_string());
    }
    // Overlength: find the byte offset of the n-th character boundary.
    let cut = s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len());
    let (keep, rest) = s.split_at(cut);
    if !is_explicit && !rest.bytes().all(|b| b == b' ') {
        return Err(exec_err(
            "22001",
            format!("value too long for type {}({})", type_label, n),
        ));
    }
    Ok(keep.to_string())
}

/// v0.35: assignment/input coercion to `character(n)` / `character
/// varying(n)`: blank-tolerant truncation (22001 on non-blank excess),
/// blank-padding for char. `n` = None means no typmod (unlimited).
/// Returns `Value::BpChar` for char (padded) and `Value::Text` for
/// varchar.
pub(crate) fn eval_char_assign(s: &str, n: Option<i32>, is_char: bool) -> Result<Value, ExecError> {
    let label = if is_char {
        "character"
    } else {
        "character varying"
    };
    let out = coerce_char_len(s, n, false, is_char, label)?;
    Ok(if is_char {
        Value::bpchar(out)
    } else {
        Value::text(out)
    })
}

/// v0.35: explicit-cast coercion to `character(n)` / `character
/// varying(n)`: silent truncation of any excess, blank-padding for char.
/// The caller rtrims bpchar sources targeting varchar (PG's
/// `varchar(bpchar)` goes through `text(bpchar)` = rtrim1); bpchar
/// sources targeting char keep their padding (PG's `bpchar()` works on
/// the padded datum).
pub(crate) fn eval_char_cast(s: &str, n: Option<i32>, is_char: bool) -> Result<Value, ExecError> {
    let label = if is_char {
        "character"
    } else {
        "character varying"
    };
    let out = coerce_char_len(s, n, true, is_char, label)?;
    Ok(if is_char {
        Value::bpchar(out)
    } else {
        Value::text(out)
    })
}

/// v0.35: assignment/input coercion to a column type. For
/// `character(n)` / `character varying(n)` targets this is PG's
/// assignment cast (blank-tolerant truncation, 22001 on non-blank
/// excess, blank-padding for char); every other target goes through
/// the explicit `eval_cast` (unchanged behavior).
pub(crate) fn eval_assign_cast(v: &Value, to: &ColType) -> Result<Value, ExecError> {
    match to {
        ColType::Char(n) => match v {
            // A bpchar source keeps its padding: PG's bpchar() works on
            // the padded datum.
            Value::Text(s) | Value::BpChar(s) => eval_char_assign(s, *n, true),
            _ => {
                let t = text_value_of(&[v]);
                match &t {
                    Value::Text(s) => eval_char_assign(s, *n, true),
                    _ => Ok(t),
                }
            }
        },
        ColType::Varchar(n) => match v {
            // PG's bpchar->varchar cast goes through text(bpchar).
            Value::BpChar(s) => eval_char_assign(crate::storage::rtrim_spaces(s), *n, false),
            Value::Text(s) => eval_char_assign(s, *n, false),
            _ => {
                let t = text_value_of(&[v]);
                match &t {
                    Value::Text(s) => eval_char_assign(s, *n, false),
                    _ => Ok(t),
                }
            }
        },
        _ => eval_cast(v, *to),
    }
}

/// v0.37: regclass output — an OID rendered as text, like PG19's
/// `regclassout`: OID 0 renders as `"-"`, a known visible relation
/// renders as its name, and any other OID renders as its decimal
/// string (never an error).
/// v1.96: PG catalog relation names and their (eternal) OIDs —
/// 'pg_class'::regclass must resolve even though catalogs are
/// virtual in this engine.
pub(crate) fn catalog_name_oid(name: &str) -> Option<u32> {
    let base = name.rsplit('.').next().unwrap_or(name);
    Some(match base {
        "pg_aggregate" => 2600,
        "pg_am" => 2601,
        "pg_type" => 1247,
        "pg_attribute" => 1249,
        "pg_proc" => 1255,
        "pg_class" => 1259,
        "pg_authid" => 1260,
        "pg_auth_members" => 1261,
        "pg_database" => 1262,
        "pg_tablespace" => 1213,
        "pg_shdepend" => 1214,
        "pg_cast" => 2605,
        "pg_constraint" => 2606,
        // v2.47: pg_depend (PG19 RelationId 2608).
        "pg_depend" => 2608,
        "pg_conversion" => 2607,
        "pg_description" => 2609,
        "pg_index" => 2610,
        "pg_language" => 2612,
        "pg_largeobject" => 2613,
        "pg_namespace" => 2615,
        "pg_opclass" => 2616,
        "pg_operator" => 2617,
        "pg_rewrite" => 2618,
        "pg_statistic" => 2619,
        // v2.33: extended-statistics catalogs (PG19 oids) and the
        // statistics views (synthetic, stable within the engine).
        "pg_statistic_ext" => 3381,
        "pg_statistic_ext_data" => 3997,
        "pg_stats" => 3996,
        "pg_stats_ext" => 3998,
        "pg_stats_ext_exprs" => 3999,
        "pg_trigger" => 2620,
        "pg_foreign_data_wrapper" => 2328,
        "pg_foreign_server" => 1417,
        "pg_foreign_table" => 3118,
        "pg_user_mapping" => 1418,
        "pg_shdescription" => 2396,
        "pg_largeobject_metadata" => 2995,
        "pg_extension" => 3079,
        "pg_policy" => 3256,
        "pg_collation" => 3456,
        "pg_default_acl" => 826,
        // v2.04: publication catalogs (PG19 pg_publication*.h).
        "pg_publication" => 6104,
        "pg_publication_rel" => 6106,
        "pg_publication_namespace" => 6237,
        _ => return None,
    })
}

/// v2.55: PG19 regclassout prints the unqualified name when the
/// relation is visible in the current search_path — its schema is
/// on the path and no earlier path schema holds a same-named
/// relation — and the schema-qualified name otherwise. Storage
/// keys are `schema.name` (bare = public).
pub(crate) fn regclass_display_name(q: &Q, key: &str) -> String {
    let (schema, leaf) = match key.split_once('.') {
        Some((s, l)) => (s, l),
        None => ("public", key),
    };
    let path = crate::storage::search_path_schemas();
    if let Some(pos) = path.iter().position(|s| s == schema) {
        let key_of = |s: &str| -> String {
            if s == "public" {
                leaf.to_string()
            } else {
                format!("{s}.{leaf}")
            }
        };
        let shadowed = path[..pos]
            .iter()
            .any(|s| q.eng.db.tables.contains_key(&key_of(s)));
        if !shadowed {
            return leaf.to_string();
        }
    }
    key.to_string()
}

pub(crate) fn regclass_display(q: &Q, oid: u32) -> String {
    if oid == 0 {
        return "-".to_string();
    }
    for (name, versions) in &q.eng.db.tables {
        if versions
            .iter()
            .any(|t| t.oid == oid && crate::storage::table_visible(t, q.snap, &q.all_xids))
        {
            return regclass_display_name(q, name);
        }
    }
    // v2.43: session temp tables render by name too (inherit.sql
    // bar / inh_temp_parent tableoid::regclass casts).
    if let Some(tm) = q.eng.db.temp_tables.get(&q.session) {
        for (name, t) in tm {
            if t.oid == oid {
                return name.clone();
            }
        }
    }
    // v2.29: synthetic index OIDs render as the index name.
    {
        let imap = crate::exec::catalog::index_oid_map(&q.eng.db, q.snap, q.own, q.session);
        if let Some((n, _)) = imap.iter().find(|(_, o)| **o == oid as i64) {
            return n.clone();
        }
    }
    // v2.34: synthetic sequence OIDs (60000 + name-sorted
    // position, pgstat::list_sequences) render as the name.
    if oid >= 60000 {
        let mut names: Vec<&String> = q.eng.db.sequences.keys().collect();
        names.sort();
        if let Some(n) = names.get((oid - 60000) as usize) {
            if q.eng.db.find_sequence(n, q.snap, q.own).is_some() {
                return regclass_display_name(q, n);
            }
        }
    }
    // v2.04: view stand-in oids (name hash) render as the view name.
    for (vname, v) in &q.eng.db.views {
        if v.iter().any(|vd| vd.dropped_xmax == 0) && crate::exec::catalog::name_oid(vname) == oid {
            return vname.clone();
        }
    }
    // v1.96: catalog OIDs render as their catalog name.
    for cand in [
        "pg_class",
        "pg_attribute",
        "pg_type",
        "pg_proc",
        "pg_authid",
        "pg_auth_members",
        "pg_database",
        "pg_namespace",
        "pg_language",
        "pg_largeobject",
        "pg_largeobject_metadata",
        "pg_default_acl",
        "pg_shdepend",
    ] {
        if catalog_name_oid(cand) == Some(oid) {
            return cand.to_string();
        }
    }
    oid.to_string()
}

/// v0.37: `CAST(x AS regclass)`, like PG19's `regclassin`: `"-"`
/// signifies OID 0 and an all-digit string is taken as the OID
/// directly (no existence check); anything else must name a visible
/// relation (42P01 otherwise). A regclass value is represented by its
/// display text (see [`regclass_display`]).
/// v2.48: like `eval_regclass_cast` but yields the OID itself as an
/// Int (set-op branch coercion regclass -> oid needs the numeric
/// form, not the display text).
pub(crate) fn eval_regclass_oid(q: &mut Q, v: &Value) -> Result<Value, ExecError> {
    if matches!(v, Value::Null) {
        return Ok(Value::Null);
    }
    let text = match eval_regclass_cast(q, v)? {
        Value::Text(s) => s.to_string(),
        other => return Ok(other),
    };
    // The display form of a resolved regclass is the (possibly
    // schema-qualified) name; resolve it once more to its OID. A
    // numeric display (unknown OID) parses directly.
    if let Ok(n) = text.parse::<u32>() {
        return Ok(Value::Int(n as i64));
    }
    if let Some(t) = q.eng.db.find_table(&text, q.snap, &q.all_xids, q.session) {
        return Ok(Value::Int(t.oid as i64));
    }
    if let Some(oid) = catalog_name_oid(&text) {
        return Ok(Value::Int(oid as i64));
    }
    if let Some((_, o)) = crate::exec::catalog::index_oid_map(&q.eng.db, q.snap, q.own, q.session)
        .iter()
        .find(|(n, _)| n.as_str() == text || n.rsplit('.').next() == Some(text.as_str()))
    {
        return Ok(Value::Int(*o));
    }
    Ok(Value::Int(crate::exec::catalog::name_oid(&text) as i64))
}

pub(crate) fn eval_regclass_cast(q: &mut Q, v: &Value) -> Result<Value, ExecError> {
    let oid: u32 = match v {
        Value::Null => return Ok(Value::Null),
        Value::Int(i) => *i as u32,
        Value::BigInt(i) => *i as u32,
        Value::SmallInt(i) => *i as u32,
        Value::Text(s) => {
            // v1.96 finishing pass: PG regclassin validates a schema
            // qualifier — an unknown schema is 42P01, not a silent
            // strip (catalog_name_oid/find_table otherwise ignore the
            // prefix entirely).
            if let Some((schema, _)) = s.split_once('.') {
                let schema = schema.trim_matches('"');
                let known = schema == "pg_catalog"
                    || schema == "public"
                    || schema == "pg_temp"
                    || q.eng.db.schemas.iter().any(|x| x == schema);
                if !known {
                    return Err(exec_err(
                        "42P01",
                        format!("relation \"{}\" does not exist", s),
                    ));
                }
            }
            if s.as_ref() == "-" {
                0
            } else if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                // PG's parseNumericOid: overflow fails soft to InvalidOid.
                s.parse::<u32>().unwrap_or(0)
            } else if let Some(oid) = catalog_name_oid(s) {
                // v1.96: catalog names resolve to their fixed OIDs.
                oid
            } else if let Some(t) = q.eng.db.find_table(s, q.snap, &q.all_xids, q.session) {
                t.oid
            } else if let Some((_, o)) =
                crate::exec::catalog::index_oid_map(&q.eng.db, q.snap, q.own, q.session)
                    .iter()
                    .find(|(n, _)| {
                        // v2.35: index names are stored bare; a
                        // schema-qualified spelling (`s.test_i`)
                        // matches on the bare suffix (the index's
                        // schema is its table's, checked loosely like
                        // the pre-existing rsplit comparison).
                        n.as_str() == s.as_ref()
                            || n.rsplit('.').next() == Some(s.as_ref())
                            || Some(n.as_str()) == s.rsplit('.').next()
                    })
            {
                // v2.29: index names resolve to their synthetic OID.
                *o as u32
            } else if let Some(key) = q.eng.db.resolve_view_key(s, q.snap, q.own) {
                // v2.04: views resolve as regclass too (PG gives
                // every relation an oid); views carry no allocated
                // oid in this engine, so the deterministic name
                // hash of the STORAGE KEY stands in (pg_class's
                // view rows use the same key — a bare name in a
                // non-public schema resolves to its qualified key).
                let _ = key;
                crate::exec::catalog::name_oid(&key)
            } else if q.eng.db.find_sequence(s, q.snap, q.own).is_some() {
                // v2.34: sequences resolve as regclass too (PG gives
                // every pg_class entry an oid); sequences carry no
                // allocated oid here, so use the pgstat synthesis
                // (60000 + name-sorted index) consistently.
                let mut names: Vec<&String> = q.eng.db.sequences.keys().collect();
                names.sort();
                let pos = names.iter().position(|n| n.as_str() == s.as_ref());
                60000 + pos.unwrap_or(0) as u32
            } else {
                // A relation name: must resolve, like PG (42P01).
                return Err(exec_err(
                    "42P01",
                    format!("relation \"{}\" does not exist", s),
                ));
            }
        }
        other => {
            return Err(exec_err(
                "42846",
                format!("cannot cast type {} to regclass", other.type_name()),
            ));
        }
    };
    Ok(Value::text(regclass_display(q, oid)))
}

/// v0.81: cast to a named composite type (`expr::t_rec`). Resolves
/// `name` against the type catalog (42704 if undefined or not a
/// composite). A `Value::Record` is coerced field-by-field: the source
/// must have at least as many fields as the target; extra source fields
/// are dropped (PG matches by position for ROW() casts); each field is
/// coerced to the target field type. A non-record source is 42846.
/// v1.38: apply a user-defined binary cast (`CREATE CAST ...
/// WITHOUT FUNCTION`) to a value. Returns `Ok(None)` when no cast is
/// registered for (value's physical type, target). The source key is
/// the value's physical type name (`integer`, `real`, `bigint`,
/// `double precision`); the target key folds builtins but keeps
/// LIKE-defined names. Validation guaranteed physical compatibility,
/// so this only reinterprets bits between the representable pairs
/// (int4<->float4, int8<->float8) or returns the value unchanged when
/// the physical types already match.
pub(crate) fn apply_binary_cast(q: &Q, v: &Value, name: &str) -> Result<Option<Value>, ExecError> {
    let src_key = v.col_type().sql_name().to_string();
    let dst_key = match cast_type_key(q.eng, name) {
        Some(k) => k,
        None => return Ok(None),
    };
    if q.eng.db.casts.get(&(src_key, dst_key)).is_none() {
        return Ok(None);
    }
    // Target's physical column type (LIKE types resolve to base).
    let dst_ct = {
        let mut cur = name;
        let ct = loop {
            if let Ok(ct) = crate::sql::coltype_by_name(cur) {
                break Some(ct);
            }
            match q
                .eng
                .db
                .types
                .get(cur)
                .and_then(|st| st.like_base.as_deref())
            {
                Some(base) => cur = base,
                None => break None,
            }
        };
        match ct {
            Some(ct) => ct,
            None => return Ok(None),
        }
    };
    match (v, dst_ct) {
        (Value::Int(i), crate::storage::ColType::Float4) => {
            Ok(Some(Value::Float4(f32::from_bits(*i as u32))))
        }
        (Value::Float4(f), crate::storage::ColType::Int) => {
            Ok(Some(Value::Int(f.to_bits() as i32 as i64)))
        }
        (Value::BigInt(i), crate::storage::ColType::Float) => {
            Ok(Some(Value::Float(f64::from_bits(*i as u64))))
        }
        (Value::Float(f), crate::storage::ColType::BigInt) => {
            Ok(Some(Value::BigInt(f.to_bits() as i64)))
        }
        _ if v.col_type() == dst_ct => Ok(Some(v.clone())),
        // No value-level rule (unreachable for validated casts) —
        // fall through to the normal cast path.
        _ => Ok(None),
    }
}

/// v2.35: PG's pg_dependencies_out rendering of an already
/// validated payload: `[{"attributes": [a, b], "dependency": d,
/// "degree": %f}, ...]` with PG snprintf float style.
fn render_pg_dependencies(text: &str) -> Option<String> {
    let parsed = super::json::parse_jsonb(text).ok()?;
    let JsonbVal::Array(items) = parsed else {
        return None;
    };
    let get = |obj: &JsonbVal, key: &str| -> Option<JsonbVal> {
        let JsonbVal::Object(pairs) = obj else {
            return None;
        };
        pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    };
    let num = |v: &JsonbVal| -> Option<f64> {
        match v {
            JsonbVal::Number(n) => Some(n.to_f64()),
            JsonbVal::Str(s) => s.trim().parse::<f64>().ok().or_else(|| {
                match s.trim().to_ascii_lowercase().as_str() {
                    "inf" | "infinity" | "+inf" | "+infinity" => Some(f64::INFINITY),
                    "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
                    "nan" => Some(f64::NAN),
                    _ => None,
                }
            }),
            _ => None,
        }
    };
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let attrs = get(item, "attributes")?;
        let JsonbVal::Array(attrs) = attrs else {
            return None;
        };
        let attr_txt: Vec<String> = attrs
            .iter()
            .map(|a| match a {
                JsonbVal::Number(n) => Some(format!("{}", n.to_f64() as i64)),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let dep = num(&get(item, "dependency")?)?;
        let degree = num(&get(item, "degree")?)?;
        let degree_txt = if degree.is_nan() {
            "NaN".to_string()
        } else if degree == f64::INFINITY {
            "Infinity".to_string()
        } else if degree == f64::NEG_INFINITY {
            "-Infinity".to_string()
        } else {
            format!("{:.6}", degree)
        };
        out.push_str(&format!(
            "{{\"attributes\": [{}], \"dependency\": {}, \"degree\": {}}}",
            attr_txt.join(", "),
            dep as i64,
            degree_txt
        ));
    }
    out.push(']');
    Some(out)
}

/// v2.35: PG's pg_ndistinct_out rendering of an already
/// validated payload: `[{"attributes": [a, b], "ndistinct": n},
/// ...]`.
fn render_pg_ndistinct(text: &str) -> Option<String> {
    let parsed = super::json::parse_jsonb(text).ok()?;
    let JsonbVal::Array(items) = parsed else {
        return None;
    };
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let JsonbVal::Object(pairs) = item else {
            return None;
        };
        let get = |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        let Some(JsonbVal::Array(attrs)) = get("attributes") else {
            return None;
        };
        let attr_txt: Vec<String> = attrs
            .iter()
            .map(|a| match a {
                JsonbVal::Number(n) => Some(format!("{}", n.to_f64() as i64)),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let Some(JsonbVal::Number(nd)) = get("ndistinct") else {
            return None;
        };
        out.push_str(&format!(
            "{{\"attributes\": [{}], \"ndistinct\": {}}}",
            attr_txt.join(", "),
            nd.to_f64() as i64
        ));
    }
    out.push(']');
    Some(out)
}

/// v2.65: PG type name of an array element type (for operator
/// error messages like "text = text[]").
pub(crate) fn array_elem_type_name(e: &ArrayElem) -> &'static str {
    match e {
        ArrayElem::Bool => "boolean",
        ArrayElem::SmallInt => "smallint",
        ArrayElem::Int => "integer",
        ArrayElem::BigInt => "bigint",
        ArrayElem::Float4 => "real",
        ArrayElem::Float => "double precision",
        ArrayElem::Numeric => "numeric",
        ArrayElem::Text | ArrayElem::Varchar | ArrayElem::Name => "text",
        ArrayElem::Char => "character",
        ArrayElem::Date => "date",
        ArrayElem::Timestamp => "timestamp without time zone",
        ArrayElem::Timestamptz => "timestamp with time zone",
        ArrayElem::Interval => "interval",
        ArrayElem::Bytea => "bytea",
        ArrayElem::Uuid => "uuid",
        _ => "text",
    }
}

pub(crate) fn eval_cast_named(q: &mut Q, v: &Value, name: &str) -> Result<Value, ExecError> {
    // v2.65: a cast to the `unknown` pseudo-type (PG19 OID 705) is
    // the identity on the value's text form — unknown is a real
    // type in PG, and a view column of unknown type is resolved
    // to text at CREATE VIEW (the create_view unspecified_types
    // case). NULL stays NULL.
    if name
        .rsplit('.')
        .next()
        .unwrap_or(name)
        .eq_ignore_ascii_case("unknown")
    {
        return Ok(match v {
            Value::Null => Value::Null,
            Value::Text(_) | Value::BpChar(_) => v.clone(),
            other => other
                .to_text()
                .map(|t| Value::text(t.as_str()))
                .unwrap_or(Value::Null),
        });
    }
    // v2.37: a cast to the `record` pseudo-type is the identity
    // (PG19: any composite value is already a record).
    if name
        .rsplit('.')
        .next()
        .unwrap_or(name)
        .eq_ignore_ascii_case("record")
    {
        return Ok(v.clone());
    }
    // v1.96: an array-to-array cast runs the ELEMENT cast function
    // (pg_cast entry for the element pair); PG checks EXECUTE on it
    // at parse time — REVOKE ALL ON FUNCTION int8(integer) FROM
    // PUBLIC makes '{1}'::int4[]::int8[] fail for non-superusers.
    if let (Some(elem_name), Value::Array(av)) = (name.strip_prefix('_'), v) {
        let src_name = elem_scalar_type(av.elem).pg_typname();
        if src_name != elem_name {
            let role = q.priv_role_override.as_deref().unwrap_or(q.role);
            let privs = function_privs_for(&q.eng.db, role, elem_name, q.snap, q.own);
            if privs & crate::storage::PRIV_USAGE != crate::storage::PRIV_USAGE {
                return Err(exec_err(
                    "42501",
                    format!("permission denied for function {}", elem_name),
                ));
            }
        }
    }
    // v0.85: cast to a domain — coerce to the base type, then enforce
    // the domain's constraints (PG19 coerce_to_domain). NULL still goes
    // through so NOT NULL domains can reject it (23502); plain casts
    // return NULL unchanged.
    let dom = q.eng.db.find_type(name).and_then(|st| st.domain.clone());
    if let Some(dom) = dom {
        if v == &Value::Null {
            return check_domain_value(q, name, v, false);
        }
        let coerced = match &dom.base {
            ColType::Composite => {
                let bn = dom.base_named.clone().ok_or_else(|| {
                    exec_err(
                        "0A000",
                        format!("domain \"{}\" has no composite base type", name),
                    )
                })?;
                // v2.50: a domain over an enum type validates through
                // the enum input path, not the composite path.
                if enum_type_labels(&q.eng.db, &bn).is_some() {
                    eval_cast_enum_inner(q, v, &bn)?
                } else {
                    eval_cast_composite_inner(q, v, &bn)?
                }
            }
            _ => eval_cast(v, dom.base.clone())?,
        };
        return check_domain_value(q, name, &coerced, false);
    }
    if v == &Value::Null {
        return Ok(Value::Null);
    }
    // v2.35: PG's statistics payload types (pg_ndistinct /
    // pg_dependencies): validate the text through the pg_input ports
    // and keep it as text (statrestore parses the payload itself).
    {
        let bare = name.rsplit('.').next().unwrap_or(name);
        if bare == "pg_ndistinct" || bare == "pg_dependencies" {
            let text = match v {
                Value::Text(t) | Value::BpChar(t) => t.to_string(),
                other => {
                    return Err(exec_err(
                        "42846",
                        format!(
                            "cannot cast type {} to {}",
                            other.type_name().to_lowercase(),
                            bare
                        ),
                    ));
                }
            };
            let valid = if bare == "pg_ndistinct" {
                super::pg_input::pg_input_validate_ndistinct(&text)
            } else {
                super::pg_input::pg_input_validate_dependencies(&text)
            };
            if let Err(f) = valid {
                return Err(match f {
                    PgInputFailure::Soft(e) => exec_err(e.code, e.message),
                    PgInputFailure::Hard(e) => e,
                });
            }
            // v2.35: store the CANONICAL rendering (PG's
            // pg_ndistinct_out / pg_dependencies_out), not the
            // input text: attributes joined ", ", degrees via
            // %f (PG snprintf float style: NaN / Infinity /
            // -Infinity, finite values with 6 decimals). The
            // canonical form is deliberately not always valid
            // input (a bare -Infinity token is not JSON), which
            // is exactly why PG's ::text::pg_dependencies chain
            // errors on funky degrees.
            let rendered = if bare == "pg_ndistinct" {
                render_pg_ndistinct(&text)
            } else {
                render_pg_dependencies(&text)
            };
            return Ok(Value::text(rendered.unwrap_or(text)));
        }
    }
    // v1.96: aclitem input (acl.c aclparse): validate and re-render
    // in canonical form. An aclitem rides as its text rendering.
    if name == "aclitem" {
        return match v {
            Value::Text(s) | Value::BpChar(s) => {
                crate::exec::pg_input_validate_aclitem(q, s).map_err(|f| match f {
                    crate::exec::PgInputFailure::Soft(e) => exec_err(e.code, e.message.clone()),
                    crate::exec::PgInputFailure::Hard(e) => e,
                })?;
                Ok(Value::text(crate::exec::normalize_aclitem(s)))
            }
            other => Err(exec_err(
                "42846",
                format!("cannot cast type {} to aclitem", other.type_name()),
            )),
        };
    }
    // v1.96: regrole (oid.c regrolein/regroleout). A name input
    // produces the role's OID (Int), so `pg_auth_members.roleid =
    // 'x'::regrole` compares OID-to-OID; an OID input produces the
    // role name text, so `member::regrole` displays the name.
    if name == "regrole" {
        return match v {
            Value::Text(s) | Value::BpChar(s) => {
                let raw = s.to_string();
                if raw == "-" {
                    return Ok(Value::Int(0));
                }
                if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                    return Ok(Value::Int(raw.parse::<i64>().unwrap_or(0)));
                }
                let rname = raw.rsplit('.').next().unwrap_or(&raw).to_string();
                if q.eng.db.find_role(&rname, q.snap, q.own).is_some() {
                    Ok(Value::Int(crate::exec::role_oid(&rname) as i64))
                } else {
                    Err(exec_err(
                        "42704",
                        format!("role \"{}\" does not exist", rname),
                    ))
                }
            }
            Value::Int(i) | Value::BigInt(i) => {
                match crate::exec::role_name_for_oid(q, *i as u32) {
                    Some(n) => Ok(Value::text(n)),
                    None => Ok(Value::text(i.to_string())),
                }
            }
            Value::SmallInt(i) => match crate::exec::role_name_for_oid(q, *i as u32) {
                Some(n) => Ok(Value::text(n)),
                None => Ok(Value::text(i.to_string())),
            },
            other => Err(exec_err(
                "42846",
                format!("cannot cast type {} to regrole", other.type_name()),
            )),
        };
    }
    // v1.96: cast to oid. A regclass display string (the only
    // name-carrying text that reaches an oid cast) resolves through
    // the catalog/table maps; digit strings parse directly (oidin).
    if name == "oid" {
        return match v {
            // PG19 pg_cast: int8 -> oid runs i8tooid, which
            // range-checks (22003 "OID out of range"); int4 ->
            // oid is a binary coercion (reinterpret as uint32);
            // int2 -> oid goes through int4 first.
            Value::BigInt(i) => {
                if *i < 0 || *i > u32::MAX as i64 {
                    Err(exec_err("22003", "OID out of range".to_string()))
                } else {
                    Ok(Value::Int(*i))
                }
            }
            Value::Int(i) => Ok(Value::Int((*i as u32) as i64)),
            Value::SmallInt(i) => Ok(Value::Int(((*i as i32) as u32) as i64)),
            Value::Text(s) | Value::BpChar(s) => {
                let raw = s.to_string();
                if raw == "-" {
                    return Ok(Value::Int(0));
                }
                if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                    return Ok(Value::Int(raw.parse::<i64>().unwrap_or(0)));
                }
                if let Some(oid) = catalog_name_oid(&raw) {
                    return Ok(Value::Int(oid as i64));
                }
                // v2.34: a regprocedure display / signature text
                // ('name()'::regprocedure::oid) resolves to the
                // function's OID; so does a regproc display name
                // ('name'::regproc::oid).
                if raw.contains('(') {
                    if let Ok(oid) = regprocedure_resolve(&q.eng.db, &raw) {
                        return Ok(Value::Int(oid as i64));
                    }
                }
                if let Some(oid) = func_oid_by_name(&q.eng.db, &raw) {
                    return Ok(Value::Int(oid as i64));
                }
                // v2.34: an index's or sequence's regclass display
                // resolves back to its oid (pgstat's enumeration
                // carries both kinds).
                let idx_seq_oid = crate::exec::list_indexes(&q.eng.db, q.snap, q.own, q.session)
                    .iter()
                    .find(|ix| ix.indexrelname == raw || ix.key == raw)
                    .map(|ix| ix.oid)
                    .or_else(|| {
                        crate::exec::list_sequences(&q.eng.db, q.snap, q.own)
                            .iter()
                            .find(|sq| sq.relname == raw || sq.key == raw)
                            .map(|sq| sq.oid)
                    });
                match q.eng.db.find_table(&raw, q.snap, &q.all_xids, q.session) {
                    Some(t) => Ok(Value::Int(t.oid as i64)),
                    // v2.04: a view's regclass display resolves back
                    // to its stand-in oid, mirroring eval_regclass_cast.
                    None if q
                        .eng
                        .db
                        .views
                        .get(&raw)
                        .is_some_and(|vs| vs.iter().any(|v| v.dropped_xmax == 0)) =>
                    {
                        Ok(Value::Int(crate::exec::catalog::name_oid(&raw) as i64))
                    }
                    None => match idx_seq_oid {
                        Some(oid) => Ok(Value::Int(oid)),
                        None => Err(exec_err(
                            "22P02",
                            format!("invalid input syntax for type oid: \"{}\"", raw),
                        )),
                    },
                }
            }
            other => Err(exec_err(
                "42846",
                format!("cannot cast type {} to oid", other.type_name()),
            )),
        };
    }
    // v2.35: regnamespace (regproc.c regnamespacein/out). The value
    // rides as the schema OID (Value::Int, matching pg_class's
    // relnamespace representation); a name input must name a known
    // schema (3F000 otherwise, like PG).
    if name == "regnamespace" {
        return match v {
            Value::Int(i) | Value::BigInt(i) => Ok(Value::Int(*i)),
            Value::SmallInt(i) => Ok(Value::Int(*i as i64)),
            Value::Text(s) | Value::BpChar(s) => {
                let raw = s.to_string();
                let base = raw
                    .rsplit('.')
                    .next()
                    .unwrap_or(&raw)
                    .trim_matches('"')
                    .to_string();
                let known = matches!(
                    base.as_str(),
                    "pg_catalog" | "public" | "information_schema" | "pg_toast" | "pg_temp"
                ) || q.eng.db.schemas.iter().any(|x| x == &base)
                    || q.eng.db.obj_schema.values().any(|x| x == &base);
                if known {
                    Ok(Value::Int(crate::exec::catalog::schema_oid(&base)))
                } else {
                    Err(exec_err(
                        "3F000",
                        format!("schema \"{}\" does not exist", base),
                    ))
                }
            }
            other => Err(exec_err(
                "42846",
                format!("cannot cast type {} to regnamespace", other.type_name()),
            )),
        };
    }
    // v2.34: regprocedure (regproc.c regprocedurein/out). The value
    // rides as its signature display text; an OID input renders the
    // signature, a signature/bare-name input resolves to it.
    if name == "regprocedure" {
        return match v {
            Value::Int(i) | Value::BigInt(i) => Ok(Value::text(regprocedure_display(q, *i as u32))),
            Value::SmallInt(i) => Ok(Value::text(regprocedure_display(q, *i as u32))),
            Value::Text(s) | Value::BpChar(s) => {
                let oid = regprocedure_resolve(&q.eng.db, s)?;
                Ok(Value::text(regprocedure_display(q, oid)))
            }
            other => Err(exec_err(
                "42846",
                format!("cannot cast type {} to regprocedure", other.type_name()),
            )),
        };
    }
    // v1.88: cast to a user-defined range / multirange type
    // (CREATE TYPE ... AS RANGE registration in the type catalog).
    if let Some((elem, multi)) = q.eng.db.find_type(name).and_then(|st| st.range) {
        let tname = Some(name.to_string());
        return match (multi, v) {
            (false, Value::Text(t)) | (false, Value::BpChar(t)) => {
                super::ranges::parse_range(elem, tname, t).map(Value::range)
            }
            (true, Value::Text(t)) | (true, Value::BpChar(t)) => {
                super::ranges::parse_multirange(elem, tname, t).map(Value::multirange)
            }
            (false, Value::Range(r)) if r.elem == elem => {
                let mut r = (**r).clone();
                r.name = tname;
                Ok(Value::range(r))
            }
            (true, Value::Range(r)) if r.elem == elem => {
                let mut m = super::ranges::multi_from_range((**r).clone());
                m.name = tname;
                Ok(Value::multirange(m))
            }
            (true, Value::Multirange(m)) if m.elem == elem => {
                let mut m = (**m).clone();
                m.name = tname;
                Ok(Value::multirange(m))
            }
            _ => Err(exec_err(
                "42804",
                format!(
                    "cannot cast type {} to {}",
                    v.type_name().to_lowercase(),
                    name
                ),
            )),
        };
    }
    // v1.38: user-defined binary casts take precedence over the
    // composite path (a LIKE-defined target is not a composite).
    if let Some(casted) = apply_binary_cast(q, v, name)? {
        return Ok(casted);
    }
    // v1.92: the geometric types have no ColType in this engine; a
    // cast to one validates the input text through the type's input
    // function (the pg_input port) and yields the canonical text
    // form — points are re-rendered from their parsed coordinates
    // (point_out); the other geometric types keep the input text
    // (their full canonicalization is not modeled).
    if super::json::sqljson_geometric_name(name) {
        let text = match v {
            Value::Text(t) | Value::BpChar(t) => t.to_string(),
            other => {
                return Err(exec_err(
                    "42846",
                    format!(
                        "cannot cast type {} to {}",
                        other.type_name().to_lowercase(),
                        name
                    ),
                ));
            }
        };
        if let Err(f) = super::pg_input::pg_input_validate_geometry(&text, name) {
            return Err(match f {
                PgInputFailure::Soft(e) => exec_err(e.code, e.message),
                PgInputFailure::Hard(e) => e,
            });
        }
        if name == "point" {
            if let Some(canon) = canonical_point_text(&text) {
                return Ok(Value::text(canon));
            }
        }
        // v2.58: lseg / path / line canonicalize through geo_input
        // (their ColType forms do the same in the typed cast path).
        let named_geo = match name {
            "lseg" => Some(ColType::Lseg),
            "path" => Some(ColType::PathGeo),
            "line" => Some(ColType::Line),
            _ => None,
        };
        if let Some(gt) = named_geo {
            if let Ok(canon) = super::geometry::geo_input(gt, &text) {
                return Ok(Value::text(canon));
            }
        }
        return Ok(Value::text(text.trim().to_string()));
    }
    // v2.50: cast to an enum type — validate the label(s) through
    // enum_in semantics (22P02 unknown label, 55P03 unsafe new value).
    if enum_type_labels(&q.eng.db, name).is_some() {
        return eval_cast_enum_inner(q, v, name);
    }
    // v2.50: cast to regtype (oid.c regtypein over a type name): the
    // value is the type's OID (Int), rendered back to the name by the
    // oid-typed output paths; unknown names are 42704.
    if name.rsplit('.').next().unwrap_or(name) == "regtype" {
        return match v {
            Value::Text(s) | Value::BpChar(s) => {
                let raw = s.trim().to_string();
                match type_oid_for_name(&q.eng.db, &raw) {
                    Some(oid) => Ok(Value::Int(oid as i64)),
                    None => Err(exec_err(
                        "42704",
                        format!("type \"{}\" does not exist", raw),
                    )),
                }
            }
            // v2.59: an OID input renders as the type's NAME
            // (regtypeout) — before, the raw number leaked into
            // projections (`aggtranstype::regtype` -> `2281` instead
            // of `internal`). Unknown OIDs keep the numeric value.
            Value::Int(i) => Ok(match type_name_for_oid(&q.eng.db, *i) {
                Some(n) => Value::text(n),
                None => Value::Int(*i),
            }),
            Value::BigInt(i) => Ok(match type_name_for_oid(&q.eng.db, *i) {
                Some(n) => Value::text(n),
                None => Value::BigInt(*i),
            }),
            other => Err(exec_err(
                "42846",
                format!("cannot cast type {} to regtype", other.type_name()),
            )),
        };
    }
    // v2.45: an array value cast to a named composite type is the
    // `name[]` array cast (the parser keeps the bare composite
    // marker for `t_rec[]`): cast each element through the
    // composite path and retag the array's element kind as Record.
    // PG19 array casts run the element cast per element; anonymous
    // row elements take the target's field names/types positionally.
    if let Value::Array(av) = v {
        let is_composite_target = q
            .eng
            .db
            .find_type(name)
            .is_some_and(|st| st.composite.is_some())
            || q.eng
                .db
                .find_table(name, q.snap, &q.all_xids, q.session)
                .is_some();
        if is_composite_target {
            let mut elems = Vec::with_capacity(av.elems.len());
            for e in &av.elems {
                elems.push(match e {
                    Value::Null => Value::Null,
                    other => eval_cast_composite_inner(q, other, name)?,
                });
            }
            return Ok(Value::Array(Box::new(crate::storage::ArrayVal {
                elem: crate::storage::ArrayElem::Record,
                dims: av.dims.clone(),
                lower: av.lower.clone(),
                elems,
            })));
        }
    }
    eval_cast_composite_inner(q, v, name)
}

/// v2.59: reverse of type_oid_for_name for regtype output: the
/// display name for a type OID, from the pg_type scan (which covers
/// builtins and user types), plus the internal pseudo-type.
pub(crate) fn type_name_for_oid(db: &Database, oid: i64) -> Option<String> {
    if oid == 2281 {
        return Some("internal".to_string());
    }
    let (_, rows) = crate::exec::catalog::pg_type_scan(db);
    for r in rows {
        if let (Value::Int(o), Value::Text(n)) = (&r.cells[0], &r.cells[1]) {
            if *o == oid {
                return Some(n.to_string());
            }
        }
    }
    None
}

/// v2.50: the OID a type name resolves to for regtype casts and the
/// synthesized pg_type/pg_enum catalogs: builtin types use their real
/// pg_type OID; user types (composite/domain/range/enum) use the
/// catalog name hash, the same scheme as `catalog::name_oid`.
pub(crate) fn type_oid_for_name(db: &Database, raw: &str) -> Option<u32> {
    let name = raw.rsplit('.').next().unwrap_or(raw);
    // v2.59: the internal pseudo-type (PG19 pg_type oid 2281) has no
    // ColType; regtypein resolves it by name.
    if name.eq_ignore_ascii_case("internal") {
        return Some(2281);
    }
    // v2.54: trailing `[]` groups (PG19 regtypein): each wraps one
    // array level, but PG has a single array type per element type,
    // so any positive number of `[]`s resolves to the same OID.
    let mut base = name;
    let mut dims = 0usize;
    while let Some(b) = base.strip_suffix("[]") {
        base = b;
        dims += 1;
    }
    let is_user_type = |n: &str| db.find_type(n).is_some();
    let is_table = |n: &str| {
        db.tables
            .keys()
            .any(|k| k.rsplit('.').next().unwrap_or(k) == n)
    };
    if dims > 0 {
        if let Ok(ect) = crate::sql::coltype_by_name(base) {
            return Some(crate::storage::ArrayElem::of(&ect).array_oid());
        }
        // A base that is itself an array-type name (`_foo`) names
        // foo's array type; `[]` of it is that same type (PG
        // array-of-array collapses to one array type).
        let elem = if is_user_type(base) || is_table(base) {
            base
        } else if let Some(stripped) = base.strip_prefix('_')
            && (is_user_type(stripped) || is_table(stripped))
        {
            stripped
        } else {
            return None;
        };
        return Some(crate::exec::catalog::name_oid(
            &crate::exec::catalog::array_type_name(db, elem),
        ));
    }
    if let Ok(ct) = crate::sql::coltype_by_name(name) {
        return Some(ct.oid() as u32);
    }
    if db.find_type(name).is_some() {
        return Some(crate::exec::catalog::name_oid(name));
    }
    // v2.54: a table's rowtype resolves too (PG19: every relation
    // has a composite type), with the pg_type_scan rowtype OID.
    if is_table(name) {
        return Some(crate::exec::catalog::name_oid(name));
    }
    None
}

/// v2.50: cast a value to the enum type `name` (PG19 enum_in over the
/// text form): scalar text validates as one label; an array value or
/// a `{...}` array-literal text validates element-wise (CastNamed
/// loses the `[]` at parse time, so the literal form is recognized by
/// its leading brace — a scalar label literally starting with `{` is
/// the one accepted ambiguity, as with composite array casts).
pub(crate) fn eval_cast_enum_inner(q: &mut Q, v: &Value, name: &str) -> Result<Value, ExecError> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Text(s) | Value::BpChar(s) => {
            if s.starts_with('{') {
                let av = parse_array_literal(s, crate::storage::ArrayElem::Text)?;
                for e in &av.elems {
                    if let Value::Text(l) = e {
                        enum_validate_label(&q.eng.db, q.own, name, l)?;
                    }
                }
                return Ok(Value::Array(Box::new(av)));
            }
            enum_validate_label(&q.eng.db, q.own, name, s)?;
            Ok(Value::text(s.clone()))
        }
        Value::Array(av) => {
            for e in &av.elems {
                match e {
                    Value::Text(l) | Value::BpChar(l) => {
                        enum_validate_label(&q.eng.db, q.own, name, l)?;
                    }
                    Value::Null => {}
                    other => return Err(cast_err(other, name)),
                }
            }
            Ok(v.clone())
        }
        other => Err(cast_err(other, name)),
    }
}

/// v1.92: canonical point_out text for a validated point literal:
/// `(x, y)` renders as `(x,y)` with shortest round-trip float
/// formatting (Rust's f64 Display, like PG's Ryu-based float8out
/// for ordinary magnitudes).
fn canonical_point_text(input: &str) -> Option<String> {
    let t = input.trim();
    let inner = t
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(t);
    let (a, b) = inner.split_once(',')?;
    let x: f64 = a.trim().parse().ok()?;
    let y: f64 = b.trim().parse().ok()?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some(format!("({},{})", x, y))
}

/// v0.81: cast to a named composite type (`expr::t_rec`). Resolves
/// `name` against the type catalog (42704 if unknown, 42846 if not a
/// composite).
pub(crate) fn eval_cast_composite_inner(
    q: &mut Q,
    v: &Value,
    name: &str,
) -> Result<Value, ExecError> {
    // v0.86: every table has a rowtype (PG19) — resolve table names to
    // their columns when the name isn't a catalog composite type.
    let table_fields: Vec<(String, ColType, Option<String>)>;
    let fields: &[(String, ColType, Option<String>)] = match q.eng.db.find_type(name) {
        Some(st) => st
            .composite
            .as_ref()
            .ok_or_else(|| exec_err("42846", format!("cannot cast type record to {}", name)))?,
        None => match q.eng.db.find_table(name, q.snap, &q.all_xids, q.session) {
            Some(t) => {
                table_fields = t
                    .columns
                    .iter()
                    .map(|(n, c)| (n.clone(), c.clone(), None))
                    .collect();
                &table_fields
            }
            None => {
                // v2.35: view rowtypes cast like table rowtypes.
                match crate::exec::viewdml::view_columns_of_db(
                    q.eng, q.snap, q.own, q.session, name,
                ) {
                    Ok(cols) => {
                        table_fields = cols.into_iter().map(|(n, c)| (n, c, None)).collect();
                        &table_fields
                    }
                    Err(_) => {
                        return Err(exec_err(
                            "42704",
                            format!("type \"{}\" does not exist", name),
                        ));
                    }
                }
            }
        },
    };
    // Own the field list: the per-field cast below needs &mut Q.
    let fields: Vec<(String, ColType, Option<String>)> = fields.to_vec();
    let fields: &[(String, ColType, Option<String>)] = &fields;
    let src = match v {
        Value::Record(fields) => fields,
        // v0.82: composite text input `'(f1,f2,...)'::mytype` — PG19
        // `record_in` format, parsed field-wise against the composite
        // definition and coerced through each field's input function.
        Value::Text(s) | Value::BpChar(s) => {
            let parsed = parse_record_literal(s, name, fields, &q.eng.db.types)?;
            let mut out = Vec::with_capacity(fields.len());
            for ((fname, _, _), val) in fields.iter().zip(parsed) {
                out.push((fname.clone(), val));
            }
            return Ok(Value::Record(out));
        }
        _ => {
            return Err(exec_err(
                "42846",
                format!("cannot cast type {:?} to {}", v.col_type(), name),
            ));
        }
    };
    if src.len() < fields.len() {
        return Err(exec_err(
            "42846",
            format!(
                "cannot cast record with {} fields to {} with {} fields",
                src.len(),
                name,
                fields.len()
            ),
        ));
    }
    let mut out = Vec::with_capacity(fields.len());
    for (i, (fname, fty, nested)) in fields.iter().enumerate() {
        let (_, sv) = &src[i];
        // v2.38: a nested composite field casts through its named
        // type (the anonymous ColType::Composite arm of eval_cast
        // cannot accept a record value).
        let cv = match (fty, nested) {
            (ColType::Composite, Some(n)) => eval_cast_named(q, sv, n)?,
            _ => eval_cast(sv, *fty)?,
        };
        out.push((fname.clone(), cv));
    }
    Ok(Value::Record(out))
}

/// v2.15: PG inet_in, reduced to validation + canonical form:
/// parse `addr[/prefix]`, render with the full-length prefix omitted
/// (inet_out). IPv6 rendering follows std's canonical form, which
/// matches PG's compressed lowercase form for ordinary inputs.
/// Returns the offending input on error.
pub(crate) fn parse_inet(s: &str) -> Result<String, String> {
    let (addr, prefix) = match s.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (s, None),
    };
    let ip: std::net::IpAddr = addr.trim().parse().map_err(|_| s.to_string())?;
    let bits: i64 = match ip {
        std::net::IpAddr::V4(_) => 32,
        std::net::IpAddr::V6(_) => 128,
    };
    let pfx: Option<i64> = match prefix {
        Some(p) => {
            let n: i64 = p.trim().parse().map_err(|_| s.to_string())?;
            if !(0..=bits).contains(&n) {
                return Err(s.to_string());
            }
            Some(n)
        }
        None => None,
    };
    match pfx {
        Some(n) if n != bits => Ok(format!("{}/{}", ip, n)),
        _ => Ok(ip.to_string()),
    }
}

/// v2.54: PG19 cidr_in (network.c network_in with is_cidr=true) —
/// like inet_in, but the value must be a network address: host bits
/// set to the right of the mask are REJECTED (22P02, "Value has bits
/// set to right of mask"), not masked, and cidr_out always shows
/// the prefix length. (Masking is what the network() function does,
/// not what cidr input does.)
pub(crate) fn parse_cidr(s: &str) -> Result<String, String> {
    let (addr, prefix) = match s.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (s, None),
    };
    let ip: std::net::IpAddr = addr.trim().parse().map_err(|_| s.to_string())?;
    let bits: i64 = match ip {
        std::net::IpAddr::V4(_) => 32,
        std::net::IpAddr::V6(_) => 128,
    };
    let pfx: i64 = match prefix {
        Some(p) => {
            let n: i64 = p.trim().parse().map_err(|_| s.to_string())?;
            if !(0..=bits).contains(&n) {
                return Err(s.to_string());
            }
            n
        }
        None => bits,
    };
    // PG19 network_in: a cidr value must not have bits set to the
    // right of the mask — error, not masking.
    let host_bits_set = match ip {
        std::net::IpAddr::V4(v4) => {
            let m: u32 = if pfx == 0 { 0 } else { u32::MAX << (32 - pfx) };
            u32::from(v4) & !m != 0
        }
        std::net::IpAddr::V6(v6) => {
            let m: u128 = if pfx == 0 {
                0
            } else {
                u128::MAX << (128 - pfx)
            };
            u128::from(v6) & !m != 0
        }
    };
    if host_bits_set {
        return Err(s.to_string());
    }
    Ok(format!("{}/{}", ip, pfx))
}

pub(crate) fn eval_cast(v: &Value, to: ColType) -> Result<Value, ExecError> {
    if v == &Value::Null {
        return Ok(Value::Null);
    }
    if v.col_type() == to {
        return Ok(v.clone());
    }
    // v2.38: jsonb -> scalar casts (PG19 jsonb.c jsonb_int2/4/8,
    // jsonb_float4/8, jsonb_numeric, jsonb_bool): the value must be
    // a scalar; JSON null yields SQL NULL; a numeric scalar casts
    // through numeric; a boolean scalar only to boolean; anything
    // else is 42846 "cannot cast jsonb <kind> to type <target>".
    if let Value::Jsonb(s) = v {
        if matches!(
            to,
            ColType::SmallInt
                | ColType::Int
                | ColType::BigInt
                | ColType::Float4
                | ColType::Float
                | ColType::Numeric(..)
                | ColType::Bool
        ) {
            let doc = parse_jsonb(s)?;
            return match doc {
                JsonbVal::Null => Ok(Value::Null),
                JsonbVal::Number(n) if to != ColType::Bool => eval_cast(&Value::Numeric(n), to),
                JsonbVal::Bool(b) if to == ColType::Bool => Ok(Value::Bool(b)),
                ref other => Err(exec_err(
                    "42846",
                    format!(
                        "cannot cast jsonb {} to type {}",
                        match other {
                            JsonbVal::Null => "null",
                            JsonbVal::Bool(_) => "boolean",
                            JsonbVal::Number(_) => "numeric",
                            JsonbVal::Str(_) => "string",
                            JsonbVal::Array(_) => "array",
                            JsonbVal::Object(_) => "object",
                        },
                        to.sql_name()
                    ),
                )),
            };
        }
    }
    match to {
        // v2.44: casts to the geometric types validate + canonicalize
        // the source's text form (PG *_in over the cast input).
        ColType::Point
        | ColType::BoxGeo
        | ColType::Circle
        | ColType::Polygon
        | ColType::Lseg
        | ColType::PathGeo
        | ColType::Line => match v {
            Value::Null => Ok(Value::Null),
            _ => {
                let t = text_value_of(&[v]);
                match t {
                    Value::Text(s) | Value::BpChar(s) => {
                        // v2.49: PG has real casts box -> polygon
                        // (box_poly) and box -> circle (box_circle);
                        // a single-argument circle(box)/polygon(box)
                        // function call may arrive here as a cast.
                        // The box reading requires the box surface
                        // shape — two parenthesized point pairs —
                        // so a flat polygon literal ('(1000,0,0,
                        // 1000)') still reads as a polygon.
                        let box_shaped =
                            s.matches("),(").count() == 1 && s.starts_with('(') && s.ends_with(')');
                        if to == ColType::Polygon && box_shaped {
                            if let Some(b) = super::geometry::parse_box(&s) {
                                let pts =
                                    vec![(b.lx, b.ly), (b.lx, b.hy), (b.hx, b.hy), (b.hx, b.ly)];
                                return Ok(Value::text(super::geometry::polygon_to_text(&pts)));
                            }
                        }
                        if to == ColType::Circle && box_shaped {
                            if let Some(b) = super::geometry::parse_box(&s) {
                                let cx = (b.hx + b.lx) / 2.0;
                                let cy = (b.hy + b.ly) / 2.0;
                                let r = ((b.hx - cx).powi(2) + (b.hy - cy).powi(2)).sqrt();
                                return Ok(Value::text(super::geometry::circle_to_text(
                                    &super::geometry::GeoCircle { cx, cy, r },
                                )));
                            }
                        }
                        // v2.58: PG cross-geo casts: lseg -> point
                        // (first endpoint, lseg_point), point -> box
                        // (degenerate box), circle -> box (bounding
                        // box), circle -> point (center), polygon ->
                        // path (closed), path -> polygon (closed only).
                        if to == ColType::Point {
                            if let Some((a, _)) = super::geometry::parse_lseg(&s) {
                                return Ok(Value::text(super::geometry::point_to_text(a.0, a.1)));
                            }
                            if let Some(c) = super::geometry::parse_circle(&s) {
                                if s.trim_start().starts_with('<') || s.matches(',').count() >= 2 {
                                    return Ok(Value::text(super::geometry::point_to_text(
                                        c.cx, c.cy,
                                    )));
                                }
                            }
                        }
                        if to == ColType::BoxGeo {
                            if false {
                                // v2.58: point -> box degenerate cast
                                // handled at eval level (typed source
                                // only); a bare literal must go through
                                // box_in, which rejects a single point.
                            }
                            if let Some(c) = super::geometry::parse_circle(&s) {
                                if s.trim_start().starts_with('<') {
                                    return Ok(Value::text(super::geometry::box_to_text(
                                        &super::geometry::GeoBox {
                                            hx: c.cx + c.r,
                                            hy: c.cy + c.r,
                                            lx: c.cx - c.r,
                                            ly: c.cy - c.r,
                                        },
                                    )));
                                }
                            }
                        }
                        if to == ColType::PathGeo {
                            if let Some(pts) = super::geometry::parse_polygon(&s) {
                                if s.trim_start().starts_with("((") {
                                    return Ok(Value::text(super::geometry::path_to_text(
                                        &pts, true,
                                    )));
                                }
                            }
                        }
                        if to == ColType::Polygon {
                            // v2.58: polygon(circle) cast — PG
                            // circle_to_poly 12-gon.
                            if s.trim_start().starts_with('<') {
                                if let Some(c) = super::geometry::parse_circle(&s) {
                                    if c.r == 0.0 {
                                        return Err(exec_err(
                                            "0A000",
                                            "cannot convert circle with radius zero to polygon",
                                        ));
                                    }
                                    let pts: Vec<(f64, f64)> = (0..12)
                                        .map(|i| {
                                            let a = 2.0 * std::f64::consts::PI * (i as f64) / 12.0;
                                            (c.cx - c.r * a.cos(), c.cy + c.r * a.sin())
                                        })
                                        .collect();
                                    return Ok(Value::text(super::geometry::polygon_to_text(&pts)));
                                }
                            }
                            if let Some(pa) = super::geometry::parse_path(&s) {
                                if pa.closed {
                                    return Ok(Value::text(super::geometry::polygon_to_text(
                                        &pa.pts,
                                    )));
                                }
                            }
                        }
                        super::geometry::geo_input(to, &s).map(Value::text)
                    }
                    _ => Err(cast_err(v, &to.sql_name())),
                }
            }
        },
        ColType::Text => Ok(text_value_of(&[v])),
        // v2.42: cast to xml — PG xmlin over the source's text form
        // (validates per the xmloption GUC at execution time in
        // exec_cast; this pure path uses DOCUMENT-or-CONTENT default
        // CONTENT semantics via xml::validate_xml_input_default).
        ColType::Xml => match v {
            Value::Xml(_) => Ok(v.clone()),
            _ => {
                let t = text_value_of(&[v]);
                match t {
                    Value::Text(s) | Value::BpChar(s) => {
                        super::xml::xml_cast_in(&s).map(Value::xml)
                    }
                    _ => Err(cast_err(v, "xml")),
                }
            }
        },
        // v1.94: cast to tsvector (PG tsvectorin on text; a tsquery
        // has no cast to tsvector — 42804 like PG).
        ColType::TsVector => match v {
            Value::Text(t) | Value::BpChar(t) => {
                super::tsearch::parse_tsvector(t).map(Value::tsvector)
            }
            Value::TsVector(_) => Ok(v.clone()),
            other => Err(exec_err(
                "42804",
                format!(
                    "cannot cast type {} to tsvector",
                    other.type_name().to_lowercase()
                ),
            )),
        },
        // v1.94: cast to tsquery (PG tsqueryin on text). The source
        // text is, overwhelmingly, a literal in the query -- cached
        // so a cast repeated over many rows (e.g. a stored tsquery
        // column compared against a `'...'::tsquery` literal) is a
        // cache hit instead of a full re-parse; see
        // tsearch::parse_tsquery_cached.
        ColType::TsQuery => match v {
            Value::Text(t) | Value::BpChar(t) => {
                super::tsearch::parse_tsquery_cached(t).map(Value::TsQuery)
            }
            Value::TsQuery(_) => Ok(v.clone()),
            other => Err(exec_err(
                "42804",
                format!(
                    "cannot cast type {} to tsquery",
                    other.type_name().to_lowercase()
                ),
            )),
        },
        // v1.88: cast to a range type (PG range_in on text; a range of
        // the same elem passes through; anything else is 42804).
        ColType::Range(elem) => match v {
            Value::Text(t) | Value::BpChar(t) => {
                super::ranges::parse_range(elem, None, t).map(Value::range)
            }
            Value::Range(r) if r.elem == elem => Ok(v.clone()),
            other => Err(exec_err(
                "42804",
                format!(
                    "cannot cast type {} to {}",
                    other.type_name().to_lowercase(),
                    super::ranges::range_type_name(elem, &None)
                ),
            )),
        },
        // v1.88: cast to a multirange type (PG multirange_in on text;
        // a single range wraps; same-elem multirange passes through).
        ColType::Multirange(elem) => match v {
            Value::Text(t) | Value::BpChar(t) => {
                super::ranges::parse_multirange(elem, None, t).map(Value::multirange)
            }
            Value::Range(r) if r.elem == elem => Ok(Value::multirange(
                super::ranges::multi_from_range((**r).clone()),
            )),
            Value::Multirange(m) if m.elem == elem => Ok(v.clone()),
            other => Err(exec_err(
                "42804",
                format!(
                    "cannot cast type {} to {}",
                    other.type_name().to_lowercase(),
                    super::ranges::multirange_type_name(elem, &None)
                ),
            )),
        },
        // v1.85: cast to jsonpath validates + normalizes through the
        // jsonpath parser (PG's jsonpathin), error 22P02.
        ColType::Jsonpath => match v {
            Value::Text(t) | Value::BpChar(t) => {
                let p = crate::exec::jsonpath::parse_jsonpath(t)?;
                Ok(Value::jsonpath(crate::exec::jsonpath::render_jsonpath(&p)))
            }
            other => Err(exec_err(
                "42804",
                format!(
                    "cannot cast type {} to jsonpath",
                    other.type_name().to_lowercase()
                ),
            )),
        },
        // v1.40: cast to tid (from text `(b,o)`, like PG's tidin).
        ColType::Tid => {
            // Identity: already a tid.
            if let Value::Tid(b, o) = v {
                return Ok(Value::Tid(*b, *o));
            }
            // Text: parse `(b,o)`.
            if let Value::Text(t) = v {
                let s = t.trim().to_string();
                let inner = s
                    .strip_prefix('(')
                    .and_then(|t| t.strip_suffix(')'))
                    .ok_or_else(|| {
                        exec_err(
                            "22P02",
                            format!("invalid input syntax for type tid: \"{s}\""),
                        )
                    })?;
                let (bs, os) = inner.split_once(',').ok_or_else(|| {
                    exec_err(
                        "22P02",
                        format!("invalid input syntax for type tid: \"{s}\""),
                    )
                })?;
                let b: u32 = bs.trim().parse().map_err(|_| {
                    exec_err(
                        "22P02",
                        format!("invalid input syntax for type tid: \"{s}\""),
                    )
                })?;
                let o: u32 = os.trim().parse().map_err(|_| {
                    exec_err(
                        "22P02",
                        format!("invalid input syntax for type tid: \"{s}\""),
                    )
                })?;
                // v2.54 fix round: PG19 tidin rejects an offset above
                // USHRT_MAX (MaxOffsetNumber fits in 65535) — the
                // bare u32 parse let '(1,65536)' through.
                if o > 65535 {
                    return Err(exec_err(
                        "22P02",
                        format!("invalid input syntax for type tid: \"{s}\""),
                    ));
                }
                return Ok(Value::Tid(b, o));
            }
            return Err(exec_err("42846", "cannot cast to tid"));
        }
        // v0.64: cast to pg_lsn (from text like '0/016AE7F8' or numeric).
        // Note: `pg_lsn(23783416)` parses as a cast (function-call syntax
        // for the type), so numeric inputs must be handled here.
        ColType::PgLsn => {
            // Identity: already pg_lsn.
            if let Value::PgLsn(lsn) = v {
                return Ok(Value::PgLsn(*lsn));
            }
            // Text: parse HIGH/LOW hex format.
            if let Value::Text(t) = v {
                let s = t.to_string();
                let parts: Vec<&str> = s.split('/').collect();
                if parts.len() != 2 {
                    return Err(exec_err("22P02", "invalid pg_lsn format"));
                }
                let high = u64::from_str_radix(parts[0], 16)
                    .map_err(|_| exec_err("22P02", "invalid pg_lsn"))?;
                let low = u64::from_str_radix(parts[1], 16)
                    .map_err(|_| exec_err("22P02", "invalid pg_lsn"))?;
                return Ok(Value::PgLsn((high << 32) | low));
            }
            // Numeric: convert via numeric_to_u64_exact (PG's pg_lsn(numeric)).
            if let Some(num) = to_numeric_opt(v) {
                if num.is_nan() {
                    return Err(exec_err("0A000", "cannot convert NaN to pg_lsn"));
                }
                if num.is_special() {
                    return Err(exec_err("0A000", "cannot convert infinity to pg_lsn"));
                }
                let lsn = numeric_to_u64_exact(&num)
                    .ok_or_else(|| exec_err("22023", "pg_lsn out of range"))?;
                return Ok(Value::PgLsn(lsn));
            }
            return Err(exec_err("42846", "cannot cast to pg_lsn"));
        }
        // v1.17: cast to xid (from integer or unsigned-decimal text,
        // like PG's xidin; `SELECT 123::xid` works in PG).
        ColType::Xid => {
            // Identity: already an xid (carried as Value::Int).
            if let Value::Int(i) = v {
                return Ok(Value::Int(*i));
            }
            // Text: parse unsigned decimal (PG's xidin).
            if let Value::Text(t) = v {
                let s = t.to_string();
                let n = s.parse::<u64>().map_err(|_| {
                    exec_err(
                        "22P02",
                        format!("invalid input syntax for type xid: \"{s}\""),
                    )
                })?;
                return Ok(Value::Int(n as i64));
            }
            // SmallInt/BigInt: widen (PG casts int2/int8 to xid).
            match v {
                Value::SmallInt(s) => return Ok(Value::Int(*s as i64)),
                Value::BigInt(b) => return Ok(Value::Int(*b)),
                _ => {}
            }
            return Err(exec_err("42846", "cannot cast to xid"));
        }
        // v2.15: cast to oid (PG's oidin: unsigned decimal text, or
        // an integer widened; values are carried as Value::Int).
        ColType::Oid => {
            if let Value::Int(i) = v {
                return Ok(Value::Int(*i));
            }
            if let Value::Text(t) = v {
                let s = t.to_string();
                let n = s.trim().parse::<u32>().map_err(|_| {
                    exec_err(
                        "22P02",
                        format!("invalid input syntax for type oid: \"{s}\""),
                    )
                })?;
                return Ok(Value::Int(n as i64));
            }
            match v {
                Value::SmallInt(s) => return Ok(Value::Int(*s as i64)),
                Value::BigInt(b) => return Ok(Value::Int(*b)),
                _ => {}
            }
            return Err(exec_err("42846", "cannot cast to oid"));
        }
        // v2.15: cast to inet (PG inet_in on the text form).
        ColType::Inet => {
            let t = text_value_of(&[v]);
            if let Value::Text(s) = &t {
                return match parse_inet(s.trim()) {
                    Ok(c) => Ok(Value::text(c)),
                    Err(m) => Err(exec_err(
                        "22P02",
                        format!("invalid input syntax for type inet: \"{m}\""),
                    )),
                };
            }
            return Err(exec_err("42846", "cannot cast to inet"));
        }
        // v2.54: cast to cidr (PG cidr_in on the text form).
        ColType::Cidr => {
            let t = text_value_of(&[v]);
            if let Value::Text(s) = &t {
                return match parse_cidr(s.trim()) {
                    Ok(c) => Ok(Value::text(c)),
                    Err(m) => Err(exec_err(
                        "22P02",
                        format!("invalid input syntax for type cidr: \"{m}\""),
                    )),
                };
            }
            return Err(exec_err("42846", "cannot cast to cidr"));
        }
        // v0.35: explicit casts to character(n) / varchar(n): silent
        // truncation of any excess, blank-padding for char. A bpchar
        // source keeps its padding for char targets (PG's bpchar()
        // works on the padded datum); for varchar targets it is first
        // rtrimmed (PG's varchar(bpchar) goes through text(bpchar)).
        // Non-text sources go through their text form.
        ColType::Char(n) => match v {
            Value::Text(s) | Value::BpChar(s) => eval_char_cast(s, n, true),
            _ => {
                let t = text_value_of(&[v]);
                match &t {
                    Value::Text(s) => eval_char_cast(s, n, true),
                    _ => Ok(t),
                }
            }
        },
        ColType::Varchar(n) => match v {
            Value::BpChar(s) => eval_char_cast(crate::storage::rtrim_spaces(s), n, false),
            Value::Text(s) => eval_char_cast(s, n, false),
            _ => {
                let t = text_value_of(&[v]);
                match &t {
                    Value::Text(s) => eval_char_cast(s, n, false),
                    _ => Ok(t),
                }
            }
        },
        // v0.36: casts to PG's one-byte `"char"` type go through charin
        // (char.c): `\ooo` is a bytea-style octal escape, otherwise the
        // FIRST byte wins (empty is NUL); charin is total, never errors.
        // int4 -> "char" is i4tochar (explicit): -128..=127 else 22003
        // `"char" out of range`. Like PG, text/bpchar/int4 are the only
        // sources with a cast to "char".
        ColType::SingleChar => match v {
            Value::Text(s) => Ok(Value::SingleChar(crate::storage::char_in(s))),
            // A bpchar source goes through text(bpchar) first (rtrim),
            // like PG's cast chain.
            Value::BpChar(s) => Ok(Value::SingleChar(crate::storage::char_in(
                crate::storage::rtrim_spaces(s),
            ))),
            Value::Int(i) => {
                if !(-128..=127).contains(i) {
                    Err(exec_err("22003", "\"char\" out of range"))
                } else {
                    Ok(Value::SingleChar(*i as u8))
                }
            }
            other => Err(cast_err(other, "\"char\"")),
        },
        ColType::Bool => cast_to_bool(v).map(Value::Bool),
        ColType::SmallInt => {
            let i = match v {
                Value::Bytea(b) => cast_bytea_to_int(b, 2, "smallint")?,
                _ => cast_to_int(v)?,
            };
            i16::try_from(i)
                .map(Value::SmallInt)
                .map_err(|_| exec_err("22003", "smallint out of range"))
        }
        ColType::Int => {
            let i = match v {
                Value::Bytea(b) => cast_bytea_to_int(b, 4, "integer")?,
                // v0.36: "char" -> int4 is chartoi4: the byte as SIGNED int8.
                Value::SingleChar(b) => i128::from(*b as i8),
                // v1.39: bit -> int4 is PG19 `bittoint4` (varbit.c),
                // an explicit-context cast (pg_cast.dat 'e').
                Value::BitString(bs) => return bit_to_int4(bs).map(|w| Value::Int(w as i64)),
                _ => cast_to_int(v)?,
            };
            i32::try_from(i)
                .map(|w| Value::Int(w as i64))
                .map_err(|_| exec_err("22003", "integer out of range"))
        }
        ColType::BigInt => {
            let i = match v {
                Value::Bytea(b) => cast_bytea_to_int(b, 8, "bigint")?,
                // v1.39: bit -> int8 is PG19 `bittoint8` (varbit.c),
                // an explicit-context cast (pg_cast.dat 'e').
                Value::BitString(bs) => return bit_to_int8(bs).map(Value::BigInt),
                _ => cast_to_int(v)?,
            };
            i64::try_from(i)
                .map(Value::BigInt)
                .map_err(|_| exec_err("22003", "bigint out of range"))
        }
        ColType::Float4 => match v {
            // v0.21: text goes through the checked float4 parser
            // (overflow/underflow are 22003, like float8); other inputs
            // widen through f64 and narrow with the same range check.
            Value::Text(s) => parse_f32_checked(s).map(Value::Float4),
            _ => narrow_to_f32(cast_to_f64(v)?).map(Value::Float4),
        },
        ColType::Float => cast_to_f64(v).map(Value::Float),
        // v0.60: numeric(p,s) casts apply PG19's typmod.
        ColType::Numeric(tm) => cast_to_numeric(v)
            .and_then(|n| apply_numeric_typmod(n, tm))
            .map(Value::Numeric),
        ColType::Date => match v {
            Value::Text(s) | Value::BpChar(s) => crate::datetime::parse_date(s)
                .map(Value::Date)
                .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e)),
            // v1.86: timestamp -> date takes its (naive) date part;
            // timestamptz -> date takes the date in the session zone
            // (PG timestamp.c). Sentinels map to sentinels.
            Value::Timestamp(m) => Ok(Value::Date(if *m == crate::datetime::TS_INFINITY {
                crate::datetime::DATE_INFINITY
            } else if *m == crate::datetime::TS_NEG_INFINITY {
                crate::datetime::DATE_NEG_INFINITY
            } else {
                (m.div_euclid(86_400_000_000)) as i32
            })),
            Value::Timestamptz(m) => {
                if *m == crate::datetime::TS_INFINITY {
                    Ok(Value::Date(crate::datetime::DATE_INFINITY))
                } else if *m == crate::datetime::TS_NEG_INFINITY {
                    Ok(Value::Date(crate::datetime::DATE_NEG_INFINITY))
                } else {
                    Ok(Value::Date(
                        crate::datetime::timestamptz_to_date(*m)
                            .map_err(|e| exec_err("22008", e))?,
                    ))
                }
            }
            other => Err(cast_err(other, "date")),
        },
        ColType::Timestamp => match v {
            Value::Text(s) | Value::BpChar(s) => crate::datetime::parse_timestamp(s)
                .map(Value::Timestamp)
                .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e)),
            // v1.86: date -> timestamp is midnight; a finite date too
            // large for a timestamp is 22008 (PG timestamp.c).
            Value::Date(d) => {
                if *d == crate::datetime::DATE_INFINITY {
                    Ok(Value::Timestamp(crate::datetime::TS_INFINITY))
                } else if *d == crate::datetime::DATE_NEG_INFINITY {
                    Ok(Value::Timestamp(crate::datetime::TS_NEG_INFINITY))
                } else {
                    // v1.86: checked multiply — the plain product
                    // overflowed i64 (debug panic) for extreme dates
                    // like 2202020-10-05 before the range check ran.
                    match (*d as i64).checked_mul(86_400_000_000) {
                        Some(m) if crate::datetime::is_valid_ts_micros(m) => {
                            Ok(Value::Timestamp(m))
                        }
                        _ => Err(exec_err("22008", "date out of range for timestamp")),
                    }
                }
            }
            // v1.86: timestamptz -> timestamp renders the instant in
            // the session zone (PG timestamptz_timestamp).
            Value::Timestamptz(m) => {
                Ok(Value::Timestamp(crate::datetime::timestamptz_to_local(*m)))
            }
            // v1.86: date + time fields combine (PG date2timestamp via
            // the + operator in the suites uses this cast path too).
            Value::TimeTz(..) => Err(cast_err(v, "timestamp without time zone")),
            other => Err(cast_err(other, "timestamp without time zone")),
        },
        ColType::Timestamptz => match v {
            Value::Text(s) | Value::BpChar(s) => crate::datetime::parse_timestamptz(s)
                .map(Value::Timestamptz)
                .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e)),
            // v1.86: date -> timestamptz is midnight in the session
            // zone, range-checked like PG (the horology probe:
            // '4714-11-24 BC'::date at UTC-2 is below the minimum).
            Value::Date(d) => {
                if *d == crate::datetime::DATE_INFINITY {
                    Ok(Value::Timestamptz(crate::datetime::TS_INFINITY))
                } else if *d == crate::datetime::DATE_NEG_INFINITY {
                    Ok(Value::Timestamptz(crate::datetime::TS_NEG_INFINITY))
                } else {
                    Ok(Value::Timestamptz(
                        crate::datetime::date_to_timestamptz(*d)
                            .map_err(|e| exec_err("22008", e))?,
                    ))
                }
            }
            // v1.86: timestamp -> timestamptz interprets the naive
            // wall time in the session zone (PG timestamp_timestamptz).
            Value::Timestamp(m) => Ok(Value::Timestamptz(
                crate::datetime::timestamp_to_timestamptz(*m).map_err(|e| exec_err("22008", e))?,
            )),
            other => Err(cast_err(other, "timestamp with time zone")),
        },
        // v1.86: time without time zone (PG time.c).
        ColType::Time => match v {
            Value::Text(s) | Value::BpChar(s) => crate::datetime::parse_time(s)
                .map(Value::Time)
                .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e)),
            Value::Timestamp(m) => Ok(Value::Time(crate::datetime::timestamp_time(*m))),
            Value::Timestamptz(m) => Ok(Value::Time(crate::datetime::timestamptz_time(*m))),
            Value::TimeTz(t, _) => Ok(Value::Time(*t)),
            // v2.46: PG19 interval_time — the interval's time
            // field wrapped into the day (months/days dropped).
            // PG19 date.c interval_time: an infinite interval is
            // 22008 "cannot convert infinite interval to time".
            Value::Interval(iv) => {
                if !iv.is_finite() {
                    return Err(exec_err(
                        "22008",
                        "cannot convert infinite interval to time",
                    ));
                }
                Ok(Value::Time(iv.micros.rem_euclid(86_400_000_000)))
            }
            other => Err(cast_err(other, "time without time zone")),
        },
        // v1.86: time with time zone (PG timetzin / timetz casts).
        ColType::TimeTz => match v {
            Value::Text(s) | Value::BpChar(s) => crate::datetime::parse_timetz(s)
                .map(|(t, o)| Value::TimeTz(t, o))
                .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e)),
            Value::Time(t) => {
                let (off, _) =
                    crate::datetime::tz_lookup_local(&crate::datetime::session_tz_name(), *t)
                        .unwrap_or((0, String::new()));
                Ok(Value::TimeTz(*t, off))
            }
            Value::Timestamptz(m) => crate::datetime::timestamptz_timetz(*m)
                .map(|(t, o)| Value::TimeTz(t, o))
                .map_err(|e| exec_err("22008", e)),
            other => Err(cast_err(other, "time with time zone")),
        },
        // v1.86: interval (PG intervalin).
        ColType::Interval => match v {
            Value::Text(s) | Value::BpChar(s) => crate::datetime::parse_interval(s)
                .map(Value::Interval)
                .map_err(|e| exec_err(crate::exec::eval::dt_sqlstate(&e), e)),
            // v2.46: PG19 time_interval — the time-of-day as an
            // interval's time field.
            Value::Time(t) => Ok(Value::Interval(crate::datetime::Interval {
                months: 0,
                days: 0,
                micros: *t,
            })),
            other => Err(cast_err(other, "interval")),
        },
        ColType::Bytea => match v {
            Value::Text(s) => crate::storage::parse_bytea(s)
                .map(Value::Bytea)
                .map_err(|e| {
                    // v0.29: PG's exact hex-format errors (22023); escape
                    // format stays 22P02 like PG.
                    use crate::storage::ByteaParseError;
                    match e {
                        ByteaParseError::OddHexDigits => {
                            exec_err("22023", "invalid hexadecimal data: odd number of digits")
                        }
                        ByteaParseError::BadHexDigit(c) => {
                            exec_err("22023", format!("invalid hexadecimal digit: \"{}\"", c))
                        }
                        ByteaParseError::Invalid => {
                            exec_err("22P02", "invalid input syntax for type bytea")
                        }
                    }
                }),
            // v0.28: integer -> bytea is big-endian binary.
            Value::SmallInt(i) => Ok(Value::Bytea(i.to_be_bytes().to_vec())),
            Value::Int(i) => Ok(Value::Bytea((*i as i32).to_be_bytes().to_vec())),
            Value::BigInt(i) => Ok(Value::Bytea(i.to_be_bytes().to_vec())),
            other => Err(cast_err(other, "bytea")),
        },
        // v1.39: `bit` target — identity for bit values (PG's bit(bit)
        // typmod cast is a no-op here since the value carries its own
        // bit length). v1.92: text input goes through bit_in
        // (BitString::parse_input), like PG's IO conversion — this is
        // what SQL/JSON behavior coercions and domain bases ride on.
        // (PG19 pg_cast.dat's int4/int8 -> bit explicit casts still
        // need the int-to-bits conversion — not yet implemented.)
        ColType::Bit => match v {
            Value::BitString(bs) => Ok(Value::BitString(bs.clone())),
            // v1.92: PG's explicit int -> bit casts: the integer's
            // two's-complement bits at its own width (the typmod
            // adjustment happens in the caller's coercion).
            Value::SmallInt(i) => Ok(Value::BitString(crate::storage::BitString {
                bitlen: 16,
                bytes: i.to_be_bytes().to_vec(),
            })),
            Value::Int(i) => Ok(Value::BitString(crate::storage::BitString {
                bitlen: 32,
                bytes: (*i as i32).to_be_bytes().to_vec(),
            })),
            Value::BigInt(i) => Ok(Value::BitString(crate::storage::BitString {
                bitlen: 64,
                bytes: i.to_be_bytes().to_vec(),
            })),
            Value::Text(s) | Value::BpChar(s) => crate::storage::BitString::parse_input(s.trim())
                .map(Value::BitString)
                .map_err(|m| exec_err("22P02", m)),
            other => Err(cast_err(other, "bit")),
        },
        ColType::Uuid => match v {
            Value::Text(s) => crate::storage::parse_uuid(s).map(Value::Uuid).map_err(|_| {
                exec_err(
                    "22P02",
                    format!("invalid input syntax for type uuid: {:?}", s),
                )
            }),
            other => Err(cast_err(other, "uuid")),
        },
        // v0.37: regclass is handled in eval_expr (needs catalog access).
        // This arm is unreachable but required for exhaustiveness.
        ColType::Regclass => Err(cast_err(v, "regclass")),
        // v2.14: regproc is handled in eval_expr (needs catalog access).
        ColType::Regproc => Err(cast_err(v, "regproc")),
        // v2.34: regprocedure likewise rides the named path.
        ColType::Regprocedure => Err(cast_err(v, "regprocedure")),
        ColType::Regnamespace => Err(cast_err(v, "regnamespace")), // v2.35
        // v0.57: casts to `name` go through namein (name.c, PG19):
        // text/bpchar input is silently truncated at 63 bytes; any
        // other source goes through its text form first. Total: never
        // errors.
        ColType::Name => match v {
            Value::Text(s) | Value::BpChar(s) => Ok(Value::text(crate::storage::truncate_name(s))),
            _ => {
                let t = text_value_of(&[v]);
                match &t {
                    Value::Text(s) => Ok(Value::text(crate::storage::truncate_name(s))),
                    _ => Ok(t),
                }
            }
        },
        // v0.73: no composite input function — nothing casts TO record.
        // v2.45: record TEXT input parses through the anonymous
        // record_in port (record[] element values round-trip through
        // their text form; PG19 array_in/record_in accept it).
        ColType::Record => match v {
            Value::Text(s) | Value::BpChar(s) => parse_anonymous_record(s),
            _ => Err(cast_err(v, "record")),
        },
        // v0.73: PG19 has record->json and text->json casts.
        // v1.82: text input is validated like PG19's `json_in`
        // (utils/adt/json.c over common/jsonapi.c): malformed JSON is
        // 22P02 `invalid input syntax for type json`. Before v1.82 the
        // `json` type name was unregistered, so these casts never got
        // here (they failed 42704 at resolution).
        ColType::Json => match v {
            Value::Record(fields) => Ok(Value::text(row_to_json_text(fields))),
            // v1.83: PG's jsonb -> json cast renders the canonical
            // jsonb text as json.
            Value::Jsonb(s) => Ok(Value::Text(s.clone())),
            Value::Text(s) | Value::BpChar(s) => {
                if parse_json(&s).is_err() {
                    return Err(exec_err(
                        "22P02",
                        "invalid input syntax for type json".to_string(),
                    ));
                }
                Ok(text_value_of(&[v]))
            }
            other => Err(cast_err(other, "json")),
        },
        // v1.83: PG19's jsonb input (utils/adt/jsonb.c `jsonb_in`):
        // validate like json, then canonicalize (keys sorted by
        // (length, bytewise) and deduplicated last-wins, numbers
        // through numeric_in). Sources: text/bpchar (which is also how
        // a `json` value arrives, since json rides as Value::Text —
        // PG's json -> jsonb cast), jsonb (identity; handled by the
        // col_type short-circuit above, kept here for direct calls),
        // and record via row_to_json text (PG's record -> jsonb).
        ColType::Jsonb => match v {
            Value::Jsonb(_) => Ok(v.clone()),
            Value::Record(fields) => {
                let t = row_to_json_text(fields);
                Ok(Value::jsonb(jsonb_canonical(&t)?))
            }
            Value::Text(s) | Value::BpChar(s) => Ok(Value::jsonb(jsonb_canonical(s)?)),
            other => Err(cast_err(other, "jsonb")),
        },
        // v0.79: real array casts (PG19 array_in/array_out semantics).
        // Text (or bpchar) input parses as a `{...}` literal through
        // the element type's input function (22P02 on bad elements, like
        // PG); array-to-array casts retype element-wise, preserving
        // dims, lower bounds, and NULL elements.
        ColType::Array(elem) => match v {
            Value::Text(s) | Value::BpChar(s) => {
                parse_array_literal(s, elem).map(|a| Value::Array(Box::new(a)))
            }
            Value::Array(a) => {
                let ty = elem_scalar_type(elem);
                let mut out = Vec::with_capacity(a.elems.len());
                for e in &a.elems {
                    out.push(eval_cast(e, ty)?);
                }
                Ok(Value::Array(Box::new(ArrayVal {
                    elem,
                    dims: a.dims.clone(),
                    lower: a.lower.clone(),
                    elems: out,
                })))
            }
            other => Err(cast_err(other, &to.sql_name())),
        },
        // v2.50: enum values ride as text labels; a bare ColType::Enum
        // target (no name channel) accepts text identity — label
        // validation happens in the named-cast path and at row-write
        // time, where the type name is known.
        ColType::Enum => match v {
            Value::Text(_) | Value::BpChar(_) => Ok(v.clone()),
            other => Err(cast_err(other, "record")),
        },
        // v0.81: the builtin eval_cast never receives a named composite
        // target (named casts resolve against the type catalog before
        // reaching it); nothing casts here.
        ColType::Composite => Err(exec_err("42846", "cannot cast to composite type here")),
    }
}

/// v2.14: regproc display (PG19 regprocout): the function's name.
/// User-function OIDs follow the pg_trigger scan scheme (40000 +
/// name-sorted index); builtin trigger functions carry real OIDs.
pub(crate) fn regproc_display(q: &Q, oid: u32) -> String {
    // PG19 regprocout: InvalidOid renders as "-".
    if oid == 0 {
        return "-".to_string();
    }
    if oid == 1291 {
        return "suppress_redundant_updates_trigger".to_string();
    }
    // v2.72: the PG19 RI trigger functions (pg_proc 1644-1655).
    // regprocout quote_identifiers them (uppercase -> double-quoted),
    // which is how pg_trigger.tgfoid::regproc renders in the suites.
    if let Some(name) = match oid {
        1644 => Some("RI_FKey_check_ins"),
        1645 => Some("RI_FKey_check_upd"),
        1646 => Some("RI_FKey_cascade_del"),
        1647 => Some("RI_FKey_cascade_upd"),
        1648 => Some("RI_FKey_restrict_del"),
        1649 => Some("RI_FKey_restrict_upd"),
        1650 => Some("RI_FKey_setnull_del"),
        1651 => Some("RI_FKey_setnull_upd"),
        1652 => Some("RI_FKey_setdefault_del"),
        1653 => Some("RI_FKey_setdefault_upd"),
        1654 => Some("RI_FKey_noaction_del"),
        1655 => Some("RI_FKey_noaction_upd"),
        _ => None,
    } {
        return format!("\"{name}\"");
    }
    // v2.36: the built-in FDW validator (pg_proc 2316).
    if oid == 2316 {
        return "postgresql_fdw_validator".to_string();
    }
    if oid >= 40000 {
        let mut names: Vec<&String> = q.eng.db.functions.keys().collect();
        names.sort();
        if let Some(n) = names.get((oid - 40000) as usize) {
            return n.to_string();
        }
    }
    oid.to_string()
}

/// v2.34: the user-function OID for a bare function name (the
/// 40000 + name-sorted-index scheme of regproc_display), if the
/// name denotes at least one user function.
pub(crate) fn func_oid_by_name(db: &crate::storage::Database, name: &str) -> Option<u32> {
    if !db.functions.contains_key(name) {
        return None;
    }
    let mut names: Vec<&String> = db.functions.keys().collect();
    names.sort();
    names
        .iter()
        .position(|n| n.as_str() == name)
        .map(|i| 40000 + i as u32)
}

/// v2.34: regprocedure display (PG19 regprocedureout): the function
/// name plus its argument types, `name(type, ...)`. Overloads share
/// the name-level OID scheme, so the first overload's signature is
/// rendered.
pub(crate) fn regprocedure_display(q: &Q, oid: u32) -> String {
    if oid >= 40000 {
        let mut names: Vec<&String> = q.eng.db.functions.keys().collect();
        names.sort();
        if let Some(n) = names.get((oid - 40000) as usize) {
            if let Some(def) = q.eng.db.functions[*n].first() {
                return format!("{}({})", n, def.arg_types.join(", "));
            }
            return format!("{n}()");
        }
    }
    oid.to_string()
}

/// v2.34: resolve regprocedure INPUT text (PG19 regprocedurein):
/// a signature `name(type, ...)` selects the matching overload, a
/// bare name must denote a function, a number is the OID itself.
/// Returns the function OID; 42883 when nothing matches.
pub(crate) fn regprocedure_resolve(
    db: &crate::storage::Database,
    raw: &str,
) -> Result<u32, ExecError> {
    let s = raw.trim().trim_matches('"');
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(s.parse::<u32>().unwrap_or(0));
    }
    if let Some(open) = s.find('(') {
        let name = s[..open].trim();
        let base = name.rsplit('.').next().unwrap_or(name);
        let inner = s[open + 1..].trim_end_matches(')').trim();
        let want: Vec<String> = if inner.is_empty() {
            Vec::new()
        } else {
            inner.split(',').map(|a| a.trim().to_lowercase()).collect()
        };
        if let Some(defs) = db.functions.get(base) {
            let norm = |a: &str| -> String {
                crate::sql::coltype_by_name(&a.to_lowercase())
                    .map(|c| c.pg_typname())
                    .unwrap_or_else(|_| a.to_lowercase())
            };
            let hit = defs.iter().any(|d| {
                d.arg_types.len() == want.len()
                    && d.arg_types
                        .iter()
                        .zip(&want)
                        .all(|(have, w)| norm(have) == norm(w))
            });
            if hit {
                return func_oid_by_name(db, base).ok_or_else(|| {
                    exec_err("42883", format!("function \"{}\" does not exist", s))
                });
            }
        }
        return Err(exec_err(
            "42883",
            format!("function \"{}\" does not exist", s),
        ));
    }
    let base = s.rsplit('.').next().unwrap_or(s);
    func_oid_by_name(db, base)
        .ok_or_else(|| exec_err("42883", format!("function \"{}\" does not exist", s)))
}

/// v2.14: `CAST(x AS regproc)`, like PG19's regprocin: a number is
/// taken as the OID directly; a name must resolve to a function
/// (42883 otherwise). The value is represented by its display text.
pub(crate) fn eval_regproc_cast(q: &mut Q, v: &Value) -> Result<Value, ExecError> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Int(i) => Ok(Value::text(regproc_display(q, *i as u32))),
        Value::BigInt(i) => Ok(Value::text(regproc_display(q, *i as u32))),
        Value::SmallInt(i) => Ok(Value::text(regproc_display(q, *i as u32))),
        Value::Text(s) => {
            let name = s.trim_matches('"');
            // v2.59: aggregate names resolve as regproc too (PG19
            // regprocin looks up pg_proc, where aggregates live).
            if q.eng.db.functions.contains_key(name)
                || q.eng.db.aggregates.contains_key(name)
                || q.eng
                    .db
                    .aggregates
                    .keys()
                    .any(|k| k.split('\u{1}').next().unwrap_or(k) == name)
                || name == "suppress_redundant_updates_trigger"
                || name == "tsvector_update_trigger"
                || name == "tsvector_update_trigger_column"
            {
                Ok(Value::text(name.to_string()))
            } else if name.chars().all(|c| c.is_ascii_digit()) {
                Ok(Value::text(regproc_display(
                    q,
                    name.parse::<u32>().unwrap_or(0),
                )))
            } else {
                Err(exec_err(
                    "42883",
                    format!("function \"{}\" does not exist", name),
                ))
            }
        }
        other => Err(cast_err(other, "regproc")),
    }
}
