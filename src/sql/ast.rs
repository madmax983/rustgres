// v1.78 mechanical split: moved verbatim from src/sql.rs (38-5702).
// Zero semantic changes; map in goals/.../hidden_files/refactor-modularize/.
use super::*;

#[derive(Debug)]
pub struct SqlError {
    pub message: String,
    /// SQLSTATE for this parse error. Syntax errors are 42601; undefined
    /// functions / wrong arity are 42883 (like Postgres' parser).
    pub code: &'static str,
}

pub(crate) fn err(msg: impl Into<String>) -> SqlError {
    SqlError {
        message: msg.into(),
        code: "42601",
    }
}

/// v1.30: outcome of `parse_ordered_set_call`. `NotWithinGroup` means
/// the call is not an ordered-set aggregate after all (only possible
/// for `rank` / `dense_rank`, which double as window functions) — the
/// caller rewinds and parses it through the generic path instead.
pub(crate) enum ParseOsError {
    NotWithinGroup,
    Sql(SqlError),
}

/// A parse-time 42883 (undefined function), like Postgres.
pub(crate) fn err_undefined(msg: impl Into<String>) -> SqlError {
    SqlError {
        message: msg.into(),
        code: "42883",
    }
}

/// v2.16: PG19 system column names (heap.c SystemAttributeByName:
/// ctid, xmin, cmin, xmax, cmax, tableoid). A user column with one
/// of these names is 42701 at CREATE TABLE / ADD COLUMN time.
/// v2.16: PG19 format_type_be-style display name for the types the
/// COLLATE / STORAGE validity messages name (parse_type.c /
/// tablecmds.c error strings).
pub(crate) fn col_type_pg_name(t: &ColType, named: Option<&str>) -> String {
    use ColType::*;
    match t {
        Int => "integer".to_string(),
        BigInt => "bigint".to_string(),
        SmallInt => "smallint".to_string(),
        Float => "double precision".to_string(),
        Float4 => "real".to_string(),
        Numeric(_) => "numeric".to_string(),
        Text => "text".to_string(),
        Char(_) => "character".to_string(),
        Varchar(_) => "character varying".to_string(),
        Bool => "boolean".to_string(),
        Date => "date".to_string(),
        Timestamp => "timestamp without time zone".to_string(),
        Timestamptz => "timestamp with time zone".to_string(),
        Time => "time without time zone".to_string(),
        TimeTz => "time with time zone".to_string(),
        Interval => "interval".to_string(),
        Bytea => "bytea".to_string(),
        Uuid => "uuid".to_string(),
        Name => "name".to_string(),
        Array(e) => format!("{}[]", array_elem_pg_name(e)),
        _ => named
            .map(|n| n.to_string())
            .unwrap_or_else(|| "text".to_string()),
    }
}

/// v2.16: display name for an array element type.
pub(crate) fn array_elem_pg_name(e: &crate::storage::ArrayElem) -> String {
    use crate::storage::ArrayElem::*;
    match e {
        Text => "text".to_string(),
        Varchar => "character varying".to_string(),
        Char => "character".to_string(),
        Name => "name".to_string(),
        Int => "integer".to_string(),
        BigInt => "bigint".to_string(),
        SmallInt => "smallint".to_string(),
        Bool => "boolean".to_string(),
        _ => "text".to_string(),
    }
}

/// v2.16: does the type carry a collation in PG19 (typcollation)?
/// Named types (domains/composites) are allowed through: a domain
/// over a collatable base is collatable, and the parse layer cannot
/// resolve the name here.
pub(crate) fn col_type_collatable(t: &ColType, named: Option<&str>) -> bool {
    use ColType::*;
    if named.is_some() {
        return true;
    }
    match t {
        Text | Varchar(_) | Char(_) | Name => true,
        Array(e) => matches!(
            e,
            crate::storage::ArrayElem::Text
                | crate::storage::ArrayElem::Varchar
                | crate::storage::ArrayElem::Char
                | crate::storage::ArrayElem::Name
        ),
        _ => false,
    }
}

/// v2.16: is the type TOAST-aware in PG19 (typstorage != 'p')?
/// Named types are allowed through (domains over varlena bases are
/// toastable; the parse layer cannot resolve the name here).
pub(crate) fn col_type_toastable(t: &ColType, named: Option<&str>) -> bool {
    use ColType::*;
    if named.is_some() {
        return true;
    }
    match t {
        Text | Varchar(_) | Char(_) | Numeric(_) | Bytea | Json | Jsonb | Composite => true,
        Array(_) => true,
        _ => false,
    }
}

pub(crate) fn is_system_column_name(name: &str) -> bool {
    matches!(
        name,
        "ctid" | "xmin" | "cmin" | "xmax" | "cmax" | "tableoid"
    )
}

/// A parse-time 42701 (duplicate_column), like Postgres.
pub(crate) fn err_duplicate(msg: impl Into<String>) -> SqlError {
    SqlError {
        message: msg.into(),
        code: "42701",
    }
}

/// A parse-time 22023 (invalid_parameter_value), like PG's
/// anychar_typmodin for bad character-type length modifiers.
pub(crate) fn err_typmod(msg: impl Into<String>) -> SqlError {
    SqlError {
        message: msg.into(),
        code: "22023",
    }
}

/// v1.45: a parse-time 22023 (invalid_parameter_value), like PG19's
/// explain_state.c rejecting bad EXPLAIN option values or option
/// combinations (e.g. `EXPLAIN option WAL requires ANALYZE`).
pub(crate) fn err_invalid_param(msg: impl Into<String>) -> SqlError {
    SqlError {
        message: msg.into(),
        code: "22023",
    }
}

/// v1.39: a parse-time 22P02 (invalid_text_representation), like PG19's
/// `bit_in` rejecting a bad digit in an `x'...'`/`b'...'` literal.
pub(crate) fn err_invalid_text(msg: impl Into<String>) -> SqlError {
    SqlError {
        message: msg.into(),
        code: "22P02",
    }
}

/// v0.28: parse the digits of a PG 16+ non-decimal integer literal (the
/// `0x`/`0o`/`0b` prefix is already stripped). Underscores between digits
/// are ignored, like Postgres. Returns None when there are no digits or
/// the value overflows i64.
pub(crate) fn parse_int_radix(digits: &str, radix: u32) -> Option<i64> {
    let clean: String = digits.chars().filter(|&c| c != '_').collect();
    if clean.is_empty() {
        return None;
    }
    i64::from_str_radix(&clean, radix).ok()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Token {
    Ident(String), // folded to lowercase unless double-quoted
    /// v0.36: double-quoted identifier, kept verbatim (no case folding).
    /// Quoted identifiers are never keywords, and quoted `"char"` is
    /// PG's one-byte "char" type (OID 18), not `character(1)`.
    QIdent(String),
    Number(String),
    Str(String),
    UStr(String),   // v0.19: U&'...' raw content (UESCAPE handled by parser)
    UIdent(String), // v0.24: U&"..." raw identifier content (UESCAPE handled by parser)
    // v1.39: `x'...'`/`b'...'` bit-string literal (PG19 scan.l xhstart):
    // the char is the normalized lowercase marker ('x' or 'b'), the
    // String is the raw digit content (validated by the parser with
    // `bit_in` semantics, not the lexer).
    BitStr(char, String),
    Param(u32), // $N parameter placeholder, 1-based
    LParen,
    RParen,
    LBracket, // v0.79: `[` array constructor / subscript / type suffix
    RBracket, // v0.79: `]` array constructor / subscript / type suffix
    Colon,    // v0.79: lone `:` (array slice bounds; `::` stays ColonColon)
    Comma,
    Semi,
    Star,
    Plus,
    Minus,   // v0.7: `-` (unary and binary)
    Slash,   // v0.7: `/`
    Percent, // v0.7: `%`
    Eq,
    FatArrow,     // v0.95: `=>` named-argument operator (PG19)
    Dot,          // v0.6: qualified refs (t.col)
    Lt,           // v0.6: <
    Gt,           // v0.6: >
    LtEq,         // v0.6: <=
    GtEq,         // v0.6: >=
    Neq,          // v0.6: <> and !=
    ColonColon,   // v0.7: `::` cast
    PipePipe,     // v0.7: `||` concat
    Pipe,         // v0.25: `|` bitwise OR
    Amp,          // v0.25: `&` bitwise AND
    AmpAmp,       // v1.88: `&&` overlap operator (PG19 gram.y Op)
    AmpLt,        // v1.91: `&<` does-not-extend-right-of (PG19 gram.y Op)
    AmpGt,        // v1.91: `&>` does-not-extend-left-of (PG19 gram.y Op)
    DashPipeDash, // v1.91: `-|-` adjacent-to (PG19 gram.y Op)
    // v1.94: text-search phrase operator `<->` (distance 1) and
    // `<N>` (explicit distance), plus the prefix NOT token `!`.
    // Lexed only when adjacent (PG19 scan.l makes `<->` the phrase
    // operator only as a contiguous token).
    PhraseOp(i64), // `<->` is PhraseOp(1); `<N>` carries N
    Bang,          // v1.94: lone `!` (an Op token in PG19 scan.l)
    BangBang,      // v1.94: `!!` — PG's tsquery NOT prefix operator
    Hash,          // v0.25: `#` bitwise XOR
    /// v1.82: JSON operators (PG19 scan.l `right_arrow`, gram.y `Op`):
    /// `->`, `->>`, `#>`, `#>>`. Lexed longest-match-first, like PG.
    Arrow, // `->`
    ArrowText,     // `->>`
    HashArrow,     // `#>`
    HashArrowText, // `#>>`
    HashMinus,     // v2.38: `#-` jsonb delete-at-path (PG19 gram.y Op)
    /// v1.83: jsonb operators (PG19 gram.y `Op`): `@>`, `<@`, `?`,
    /// `?|`, `?&`. The `?` family lexes out of the v0.86 `?`-led branch
    /// below (exact matches only; `?=` etc. stay `Op`).
    AtGt, // `@>`
    /// v1.85: `@?` (jsonpath exists) and `@@` (jsonpath match) —
    /// PG19 gram.y `Op` for (jsonb, jsonpath).
    AtQuestion, // `@?`
    AtAt,          // `@@`
    LtAt,          // `<@`
    Question,      // `?`
    QuestionPipe,  // `?|`
    QuestionAmp,   // `?&`
    Tilde,         // v0.25: `~` bitwise NOT (unary)
    TildeStar,     // v0.68: `~*` POSIX regex match, case-insensitive
    BangTilde,     // v0.68: `!~` POSIX regex non-match
    BangTildeStar, // v0.68: `!~*` POSIX regex non-match, case-insensitive
    Shl,           // v0.25: `<<` shift left
    Shr,           // v0.25: `>>` shift right
    At,            // v0.21: `@` prefix abs operator
    PipeSlash,     // v0.21: `|/` prefix sqrt operator
    PipePipeSlash, // v0.21: `||/` prefix cbrt operator
    Caret,         // v0.7: `^` exponentiation
    StarEq,        // v0.81: `*=` PG19 record-image equality (record_image_eq)
    /// v0.86: user-defined operator name starting with `?` (e.g. `?=`).
    /// Only `?`-led sequences lex here; every other operator character
    /// already has its own token. Used in `CREATE OPERATOR`'s name
    /// position; the expression parser rejects it (42601) since custom
    /// operators are not overloadable into expressions.
    Op(String),
    EOF,
}

/// Parse a single-quoted string starting at `chars[*i]` (which must be `'`);
/// `''` is an escaped quote. Advances `*i` past the closing quote.
pub(crate) fn parse_single_quoted(chars: &[char], i: &mut usize) -> Result<String, SqlError> {
    assert_eq!(chars[*i], '\'');
    *i += 1;
    let mut s = String::new();
    loop {
        if *i >= chars.len() {
            return Err(err("unterminated string literal"));
        }
        if chars[*i] == '\'' {
            if *i + 1 < chars.len() && chars[*i + 1] == '\'' {
                s.push('\'');
                *i += 2;
            } else {
                *i += 1;
                break;
            }
        } else {
            s.push(chars[*i]);
            *i += 1;
        }
    }
    Ok(s)
}

/// Process `E'...'` escape sequences: `\n`, `\t`, `\b`, `\f`, `\r`,
/// `\\`, `\'`, `\uXXXX`, `\UXXXXXXXX`, and octal `\ooo`.
pub(crate) fn unescape_e_string(s: &str) -> Result<String, SqlError> {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            let c = s[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        i += 1;
        if i >= b.len() {
            return Err(err("unterminated escape sequence"));
        }
        match b[i] {
            b'n' => {
                out.push('\n');
                i += 1;
            }
            b't' => {
                out.push('\t');
                i += 1;
            }
            b'b' => {
                out.push('\x08');
                i += 1;
            }
            b'f' => {
                out.push('\x0c');
                i += 1;
            }
            b'r' => {
                out.push('\r');
                i += 1;
            }
            b'\\' => {
                out.push('\\');
                i += 1;
            }
            b'\'' => {
                out.push('\'');
                i += 1;
            }
            b'u' => {
                // \uXXXX
                if i + 4 >= b.len() {
                    return Err(err("invalid \\u escape"));
                }
                let hex = &s[i + 1..i + 5];
                let cp = u32::from_str_radix(hex, 16).map_err(|_| err("invalid \\u escape"))?;
                out.push(char::from_u32(cp).ok_or_else(|| err("invalid \\u escape"))?);
                i += 5;
            }
            b'U' => {
                // \UXXXXXXXX
                if i + 8 >= b.len() {
                    return Err(err("invalid \\U escape"));
                }
                let hex = &s[i + 1..i + 9];
                let cp = u32::from_str_radix(hex, 16).map_err(|_| err("invalid \\U escape"))?;
                out.push(char::from_u32(cp).ok_or_else(|| err("invalid \\U escape"))?);
                i += 9;
            }
            b'0'..=b'7' => {
                // Octal \ooo (up to 3 digits).
                let mut val: u32 = 0;
                let mut n = 0;
                while n < 3 && i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                    val = val * 8 + (b[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                out.push(char::from_u32(val).ok_or_else(|| err("invalid octal escape"))?);
            }
            _ => return Err(err(format!("invalid escape sequence '\\{}'", b[i] as char))),
        }
    }
    Ok(out)
}

/// Decode a `U&'...'` string with the given escape character.
/// `\\` followed by 4 hex digits = 16-bit code unit, `\\+` followed by 6
/// hex digits = 32-bit code point. `\\` followed by the escape char itself
/// is a literal escape char. Returns None on invalid escapes.
/// v0.24: PG prohibits certain UESCAPE characters: hex digits, '+',
/// quotes, and whitespace are all invalid ("invalid Unicode escape
/// character").
pub(crate) fn is_valid_uescape(c: char) -> bool {
    !(c.is_ascii_hexdigit() || c == '+' || c == '\'' || c == '"' || c.is_whitespace())
}

pub(crate) fn decode_ustr(s: &str, escape: char) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != escape {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // Escape sequence.
        i += 1;
        if i >= chars.len() {
            return None;
        }
        if chars[i] == escape {
            out.push(escape);
            i += 1;
        } else if chars[i] == '+' {
            // \+XXXXXX (6 hex digits).
            i += 1;
            if i + 6 > chars.len() {
                return None;
            }
            let hex: String = chars[i..i + 6].iter().collect();
            let cp = u32::from_str_radix(&hex, 16).ok()?;
            out.push(char::from_u32(cp)?);
            i += 6;
        } else {
            // \\XXXX (4 hex digits).
            if i + 4 > chars.len() {
                return None;
            }
            let hex: String = chars[i..i + 4].iter().collect();
            let cp = u32::from_str_radix(&hex, 16).ok()?;
            out.push(char::from_u32(cp)?);
            i += 4;
        }
    }
    Some(out)
}

/// Consume PG19's `{decinteger}` (`{decdigit}(_?{decdigit})*` in
/// `scan.l`): digits with single underscores allowed only *between*
/// digits, so `1_000` lexes as 1000 but `1__2` and `1_` stop at the
/// underscore.
pub(crate) fn consume_dec_digits(chars: &[char], i: &mut usize) {
    let mut prev_was_digit = false;
    while *i < chars.len() {
        let ch = chars[*i];
        if ch.is_ascii_digit() {
            prev_was_digit = true;
            *i += 1;
        } else if ch == '_'
            && prev_was_digit
            && *i + 1 < chars.len()
            && chars[*i + 1].is_ascii_digit()
        {
            *i += 1;
        } else {
            break;
        }
    }
}

pub(crate) fn tokenize(input: &str) -> Result<Vec<Token>, SqlError> {
    // A `str`'s char count can never exceed its byte length, so this is a
    // safe upper bound that guarantees `chars` never regrows (Chars'
    // size_hint lower bound is byte_len/4, sized for all-4-byte UTF-8, and
    // badly undershoots for the ASCII-heavy SQL text this tokenizes).
    let mut chars: Vec<char> = Vec::with_capacity(input.len());
    chars.extend(input.chars());
    let mut i = 0;
    // Every token consumes at least one char (comments consume chars but
    // push nothing), plus exactly one more for the trailing `Token::EOF`,
    // so `chars.len() + 1` is a safe upper bound that guarantees `toks`
    // never regrows either.
    let mut toks = Vec::with_capacity(chars.len() + 1);
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // `--` line comment
        if c == '-' && i + 1 < chars.len() && chars[i + 1] == '-' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // `-` (minus) when not starting a `--` comment.
        // v1.82: `->` / `->>` lex as single tokens (PG19 scan.l
        // `right_arrow`); longest match first. A `-` followed by `>`
        // with no space between is always the arrow, never minus.
        if c == '-' {
            // v1.91: `-|-` (range adjacency) lexes as one token (PG19
            // gram.y `Op`); checked before the arrow forms.
            if i + 2 < chars.len() && chars[i + 1] == '|' && chars[i + 2] == '-' {
                toks.push(Token::DashPipeDash);
                i += 3;
            } else if i + 1 < chars.len() && chars[i + 1] == '>' {
                if i + 2 < chars.len() && chars[i + 2] == '>' {
                    toks.push(Token::ArrowText);
                    i += 3;
                } else {
                    toks.push(Token::Arrow);
                    i += 2;
                }
            } else {
                toks.push(Token::Minus);
                i += 1;
            }
            continue;
        }
        // `::` cast operator; a lone `:` is the array-slice bound
        // separator (v0.79).
        if c == ':' {
            if i + 1 < chars.len() && chars[i + 1] == ':' {
                toks.push(Token::ColonColon);
                i += 2;
            } else {
                toks.push(Token::Colon);
                i += 1;
            }
            continue;
        }
        // v0.79: `[` and `]` — array constructors, subscripts, slices,
        // and `type[]` suffixes.
        if c == '[' {
            toks.push(Token::LBracket);
            i += 1;
            continue;
        }
        if c == ']' {
            toks.push(Token::RBracket);
            i += 1;
            continue;
        }
        // `||/` prefix cbrt, `|/` prefix sqrt, `||` concatenation,
        // `|` bitwise OR. Longest match first.
        if c == '|' {
            if i + 2 < chars.len() && chars[i + 1] == '|' && chars[i + 2] == '/' {
                toks.push(Token::PipePipeSlash);
                i += 3;
            } else if i + 1 < chars.len() && chars[i + 1] == '/' {
                toks.push(Token::PipeSlash);
                i += 2;
            } else if i + 2 < chars.len() && chars[i + 1] == '&' && chars[i + 2] == '>' {
                toks.push(Token::Op("|&>".to_string()));
                i += 3;
            } else if i + 2 < chars.len() && chars[i + 1] == '>' && chars[i + 2] == '>' {
                toks.push(Token::Op("|>>".to_string()));
                i += 3;
            } else if i + 1 < chars.len() && chars[i + 1] == '|' {
                toks.push(Token::PipePipe);
                i += 2;
            } else {
                toks.push(Token::Pipe);
                i += 1;
            }
            continue;
        }
        // v0.25: `&` bitwise AND, `#` bitwise XOR, `~` bitwise NOT.
        // v1.88: `&&` (overlap) lexes as one token, like PG.
        // v1.91: `&<` / `&>` (range overleft/overright) likewise.
        if c == '&' {
            if i + 1 < chars.len() && chars[i + 1] == '&' {
                toks.push(Token::AmpAmp);
                i += 2;
            } else if i + 2 < chars.len() && chars[i + 1] == '<' && chars[i + 2] == '|' {
                toks.push(Token::Op("&<|".to_string()));
                i += 3;
            } else if i + 1 < chars.len() && chars[i + 1] == '<' {
                toks.push(Token::AmpLt);
                i += 2;
            } else if i + 1 < chars.len() && chars[i + 1] == '>' {
                toks.push(Token::AmpGt);
                i += 2;
            } else {
                toks.push(Token::Amp);
                i += 1;
            }
            continue;
        }
        // v1.82: `#>` / `#>>` lex as single tokens (PG19 gram.y `Op`);
        // longest match first, like the `|` family above.
        if c == '#' {
            if i + 1 < chars.len() && chars[i + 1] == '#' {
                // v2.58: `##` (geometric closest-point operator, PG19
                // gram.y `Op`) lexes as one generic Op token.
                toks.push(Token::Op("##".to_string()));
                i += 2;
            } else if i + 1 < chars.len() && chars[i + 1] == '-' {
                // v2.38: `#-` (jsonb delete at path) is one Op token.
                toks.push(Token::HashMinus);
                i += 2;
            } else if i + 1 < chars.len() && chars[i + 1] == '>' {
                if i + 2 < chars.len() && chars[i + 2] == '>' {
                    toks.push(Token::HashArrowText);
                    i += 3;
                } else {
                    toks.push(Token::HashArrow);
                    i += 2;
                }
            } else {
                toks.push(Token::Hash);
                i += 1;
            }
            continue;
        }
        if c == '~' {
            if i + 1 < chars.len() && chars[i + 1] == '=' {
                // v2.58: `~=` (geometric same-as, PG19 gram.y `Op`)
                // lexes as one generic Op token; without this it was
                // split into `~` (regex/bitnot) + `=`.
                toks.push(Token::Op("~=".to_string()));
                i += 2;
                continue;
            }
            // v2.62: `~<~`, `~<=~`, `~>~`, `~>=~` (PG19 text/bpchar
            // pattern comparisons, gram.y `Op`) lex as single generic
            // Op tokens; without this `~<~` split into `~` + `<`.
            if i + 2 < chars.len()
                && (chars[i + 1] == '<' || chars[i + 1] == '>')
                && chars[i + 2] == '~'
            {
                let op: String = chars[i..i + 3].iter().collect();
                toks.push(Token::Op(op));
                i += 3;
                continue;
            }
            if i + 3 < chars.len()
                && (chars[i + 1] == '<' || chars[i + 1] == '>')
                && chars[i + 2] == '='
                && chars[i + 3] == '~'
            {
                let op: String = chars[i..i + 4].iter().collect();
                toks.push(Token::Op(op));
                i += 4;
                continue;
            }
            // v0.68: `~*` lexes as one operator token (PG lexes the
            // multi-char regex operators as single Op tokens); a lone
            // `~` stays the unary bitwise NOT.
            if i + 1 < chars.len() && chars[i + 1] == '*' {
                toks.push(Token::TildeStar);
                i += 2;
            } else {
                toks.push(Token::Tilde);
                i += 1;
            }
            continue;
        }
        // v0.21: `@` prefix absolute-value operator.
        // v1.83: `@>` (jsonb containment) lexes as one token, like PG.
        if c == '@' {
            if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] == '@' {
                // v2.58: `@-@` (geometric length, prefix, PG19 gram.y
                // `Op`) lexes as one generic Op token when contiguous;
                // `@ - @x` (spaced) keeps the old abs/neg reading.
                toks.push(Token::Op("@-@".to_string()));
                i += 3;
            } else if i + 1 < chars.len() && chars[i + 1] == '>' {
                toks.push(Token::AtGt);
                i += 2;
            } else if i + 1 < chars.len() && chars[i + 1] == '?' {
                // v1.85: `@?` jsonpath exists operator.
                toks.push(Token::AtQuestion);
                i += 2;
            } else if i + 1 < chars.len() && chars[i + 1] == '@' {
                // v1.85: `@@` jsonpath match operator.
                toks.push(Token::AtAt);
                i += 2;
            } else {
                toks.push(Token::At);
                i += 1;
            }
            continue;
        }
        // `/* ... */` block comment
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            if i + 1 >= chars.len() {
                return Err(err("unterminated block comment"));
            }
            i += 2;
            continue;
        }
        // v0.19: `U&'...'` Unicode escape string prefix (must come before
        // the identifier branch, since `&` is not an identifier char).
        if (c == 'u' || c == 'U')
            && i + 2 < chars.len()
            && chars[i + 1] == '&'
            && chars[i + 2] == '\''
        {
            i += 2; // consume `U&`, now at the quote
            let s = parse_single_quoted(&chars, &mut i)?;
            toks.push(Token::UStr(s));
            continue;
        }
        // v0.24: `U&"..."` Unicode escape quoted identifier.
        if (c == 'u' || c == 'U')
            && i + 2 < chars.len()
            && chars[i + 1] == '&'
            && chars[i + 2] == '"'
        {
            i += 2; // consume `U&`, now at the quote
            i += 1; // consume opening `"`
            let mut s = String::new();
            loop {
                if i >= chars.len() {
                    return Err(err("unterminated quoted identifier"));
                }
                if chars[i] == '"' {
                    if i + 1 < chars.len() && chars[i + 1] == '"' {
                        s.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    s.push(chars[i]);
                    i += 1;
                }
            }
            toks.push(Token::UIdent(s));
            continue;
        }
        // v0.19: `E'...'` escape string prefix.
        if (c == 'e' || c == 'E') && i + 1 < chars.len() && chars[i + 1] == '\'' {
            i += 1; // consume `E`, now at the quote
            let s = parse_single_quoted(&chars, &mut i)?;
            toks.push(Token::Str(unescape_e_string(&s)?));
            continue;
        }
        // v1.39: `x'...'`/`b'...'` bit-string literal prefixes (PG19
        // scan.l xhstart: no space allowed between the prefix and the
        // quote, and the scanner prepends the marker to the literal).
        // Validation happens in the parser (`bit_in` semantics); the
        // lexer only captures the raw digits.
        if (c == 'x' || c == 'X' || c == 'b' || c == 'B')
            && i + 1 < chars.len()
            && chars[i + 1] == '\''
        {
            let marker = c.to_ascii_lowercase();
            i += 1; // consume the prefix, now at the quote
            let s = parse_single_quoted(&chars, &mut i)?;
            toks.push(Token::BitStr(marker, s));
            continue;
        }
        match c {
            '(' => {
                toks.push(Token::LParen);
                i += 1;
            }
            ')' => {
                toks.push(Token::RParen);
                i += 1;
            }
            ',' => {
                toks.push(Token::Comma);
                i += 1;
            }
            ';' => {
                toks.push(Token::Semi);
                i += 1;
            }
            '*' => {
                // v0.81: `*=` is PG19's record-image equality operator.
                if i + 1 < chars.len() && chars[i + 1] == '=' {
                    toks.push(Token::StarEq);
                    i += 2;
                } else {
                    toks.push(Token::Star);
                    i += 1;
                }
            }
            '+' => {
                toks.push(Token::Plus);
                i += 1;
            }
            '/' => {
                toks.push(Token::Slash);
                i += 1;
            }
            '%' => {
                toks.push(Token::Percent);
                i += 1;
            }
            '^' => {
                toks.push(Token::Caret);
                i += 1;
            }
            '=' => {
                // v0.95: `=>` is the named-argument operator (PG19); a
                // bare `=` is equality.
                if i + 1 < chars.len() && chars[i + 1] == '>' {
                    toks.push(Token::FatArrow);
                    i += 2;
                } else {
                    toks.push(Token::Eq);
                    i += 1;
                }
            }
            '<' => {
                // v1.94: `<->` / `<N>` text-search phrase operators —
                // only when the closing `>` lands before any non-digit
                // (PG19 scan.l lexes the phrase operator contiguously).
                if i + 3 < chars.len() && chars[i + 1] == '-' && chars[i + 2] == '>' {
                    toks.push(Token::PhraseOp(1));
                    i += 3;
                } else if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
                    let mut j = i + 1;
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                    if j < chars.len() && chars[j] == '>' {
                        let digits: String = chars[i + 1..j].iter().collect();
                        let n: i64 = digits.parse().unwrap_or(i64::MAX);
                        toks.push(Token::PhraseOp(n));
                        i = j + 1;
                    } else {
                        toks.push(Token::Lt);
                        i += 1;
                    }
                } else if i + 2 < chars.len() && chars[i + 1] == '<' && chars[i + 2] == '|' {
                    toks.push(Token::Op("<<|".to_string()));
                    i += 3;
                } else if i + 1 < chars.len() && chars[i + 1] == '^' {
                    toks.push(Token::Op("<^".to_string()));
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1] == '<' {
                    toks.push(Token::Shl);
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1] == '@' {
                    // v1.83: `<@` jsonb contained-by.
                    toks.push(Token::LtAt);
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1] == '=' {
                    toks.push(Token::LtEq);
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1] == '>' {
                    toks.push(Token::Neq);
                    i += 2;
                } else {
                    toks.push(Token::Lt);
                    i += 1;
                }
            }
            '>' => {
                if i + 1 < chars.len() && chars[i + 1] == '^' {
                    toks.push(Token::Op(">^".to_string()));
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1] == '>' {
                    toks.push(Token::Shr);
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1] == '=' {
                    toks.push(Token::GtEq);
                    i += 2;
                } else {
                    toks.push(Token::Gt);
                    i += 1;
                }
            }
            '!' => {
                if i + 1 < chars.len() && chars[i + 1] == '=' {
                    toks.push(Token::Neq);
                    i += 2;
                } else if i + 1 < chars.len() && chars[i + 1] == '~' {
                    // v0.68: `!~` / `!~*` POSIX regex non-match operators
                    // lex as single tokens, like PG.
                    if i + 2 < chars.len() && chars[i + 2] == '*' {
                        toks.push(Token::BangTildeStar);
                        i += 3;
                    } else {
                        toks.push(Token::BangTilde);
                        i += 2;
                    }
                } else if i + 1 < chars.len() && chars[i + 1] == '!' {
                    // v1.94: `!!` glues into one Op token in PG19
                    // scan.l — the tsquery NOT prefix operator.
                    toks.push(Token::BangBang);
                    i += 2;
                } else {
                    // v1.94: a lone `!` stays an Op token (PG19
                    // resolves it — and fails — as a prefix operator).
                    toks.push(Token::Bang);
                    i += 1;
                }
            }
            '\'' => {
                // single-quoted string, '' is an escaped quote
                i += 1;
                let mut s = String::new();
                loop {
                    if i >= chars.len() {
                        return Err(err("unterminated string literal"));
                    }
                    if chars[i] == '\'' {
                        if i + 1 < chars.len() && chars[i + 1] == '\'' {
                            s.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        s.push(chars[i]);
                        i += 1;
                    }
                }
                toks.push(Token::Str(s));
            }
            '"' => {
                // double-quoted identifier: kept verbatim (no case folding)
                // v0.36: distinct QIdent token so the parser can tell
                // quoted `"char"` (PG's 1-byte type) from unquoted `char`
                // (character(1)); quoted identifiers are never keywords.
                i += 1;
                let mut s = String::new();
                loop {
                    if i >= chars.len() {
                        return Err(err("unterminated quoted identifier"));
                    }
                    if chars[i] == '"' {
                        if i + 1 < chars.len() && chars[i + 1] == '"' {
                            s.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        s.push(chars[i]);
                        i += 1;
                    }
                }
                toks.push(Token::QIdent(s));
            }
            // v0.24: `$tag$...$tag$` dollar-quoted string, or `$N`
            // parameter placeholder. A `$` that opens neither falls to
            // the syntax error below.
            '$' => {
                // Try a dollar-quote opening delimiter `$tag$`: the tag
                // follows identifier rules (or is empty for `$$`) and may
                // not start with a digit (that would be `$N`).
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                let tag: String = chars[i + 1..j].iter().collect();
                // A digit-start tag (e.g. `$1`) is a parameter, never a
                // dollar-quote delimiter.
                let is_open = j < chars.len()
                    && chars[j] == '$'
                    && (tag.is_empty() || !tag.chars().next().unwrap().is_ascii_digit());
                if is_open {
                    let delim: Vec<char> = format!("${}$", tag).chars().collect();
                    let mut k = j + 1;
                    let mut close = None;
                    while k + delim.len() <= chars.len() {
                        if chars[k..k + delim.len()] == delim[..] {
                            close = Some(k);
                            break;
                        }
                        k += 1;
                    }
                    match close {
                        Some(c) => {
                            let content: String = chars[j + 1..c].iter().collect();
                            toks.push(Token::Str(content));
                            i = c + delim.len();
                            continue;
                        }
                        None => {
                            return Err(err("unterminated dollar-quoted string"));
                        }
                    }
                }
                // `$N` parameter placeholder (only when `$` starts the
                // token; `$` inside an identifier, e.g. `a$1`, keeps the
                // old behavior).
                if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
                    i += 1;
                    let start = i;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    let raw: String = chars[start..i].iter().collect();
                    let n: u32 = raw
                        .parse()
                        .map_err(|_| err(format!("bad parameter number \"${}\"", raw)))?;
                    if n == 0 {
                        return Err(err("parameter number must be >= 1"));
                    }
                    toks.push(Token::Param(n));
                } else {
                    return Err(err("unexpected character '$'"));
                }
            }
            _ if c.is_ascii_digit()
                || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) =>
            {
                let start = i;
                // v0.28: PG 16+ non-decimal integer literals: 0x/0X hex,
                // 0o/0O octal, 0b/0B binary. Underscores may separate digits.
                let radix = if c == '0' && i + 1 < chars.len() {
                    match chars[i + 1] {
                        'x' | 'X' => Some(16u32),
                        'o' | 'O' => Some(8u32),
                        'b' | 'B' => Some(2u32),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(r) = radix {
                    i += 2;
                    // PG: underscores may only appear *between* digits, so
                    // only consume one when a digit follows it.
                    let mut prev_was_digit = false;
                    while i < chars.len() {
                        let ch = chars[i];
                        if ch.is_digit(r) {
                            prev_was_digit = true;
                            i += 1;
                        } else if ch == '_'
                            && prev_was_digit
                            && i + 1 < chars.len()
                            && chars[i + 1].is_digit(r)
                        {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    // v0.28: PG 16+ rejects an identifier char immediately
                    // after a numeric literal ("trailing junk after numeric
                    // literal", 42601) instead of reading it as an alias.
                    if i < chars.len() && (chars[i].is_alphabetic() || chars[i] == '_') {
                        return Err(err("trailing junk after numeric literal"));
                    }
                } else {
                    // v0.40: PG's `{decinteger}` allows single underscores
                    // between digits (`1_000` = 1000), like the radix
                    // branch above.
                    consume_dec_digits(&chars, &mut i);
                    if i < chars.len() && chars[i] == '.' {
                        i += 1;
                        consume_dec_digits(&chars, &mut i);
                    }
                    if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                        let mut j = i + 1;
                        if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
                            j += 1;
                        }
                        if j < chars.len() && chars[j].is_ascii_digit() {
                            i = j;
                            consume_dec_digits(&chars, &mut i);
                        }
                    }
                    // v0.40: PG 16+ rejects an identifier char immediately
                    // after a decimal numeric literal ("trailing junk after
                    // numeric literal", 42601) instead of reading it as an
                    // alias — the decimal half of the v0.28 check above.
                    if i < chars.len() && (chars[i].is_alphabetic() || chars[i] == '_') {
                        return Err(err("trailing junk after numeric literal"));
                    }
                }
                toks.push(Token::Number(chars[start..i].iter().collect()));
            }
            // A `.` that does not start a number is the qualifier dot.
            '.' => {
                toks.push(Token::Dot);
                i += 1;
            }
            _ if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
                {
                    i += 1;
                }
                let span = &chars[start..i];
                // Fast path: SQL identifiers are ASCII in virtually every
                // real query (Postgres's own unquoted-identifier folding
                // is itself ASCII-only), so build the lowercase text
                // directly in one allocation instead of collecting the
                // original-case text and then `.to_lowercase()`-ing a
                // second String. Non-ASCII identifiers keep the original
                // two-step path exactly, since `to_lowercase()` handles
                // full-Unicode case folding (e.g. context-sensitive Greek
                // final sigma) that a per-char map cannot.
                let word: String = if span.iter().all(|c| c.is_ascii()) {
                    let mut s = String::with_capacity(span.len());
                    for c in span {
                        s.push(c.to_ascii_lowercase());
                    }
                    s
                } else {
                    let raw: String = span.iter().collect();
                    raw.to_lowercase()
                };
                toks.push(Token::Ident(word));
            }
            // v0.86: `?`-led operator names (e.g. `?=` in
            // `CREATE OPERATOR ?=`). `?` previously errored, so no
            // working statement can contain one; lex `?` plus any
            // following operator characters as a single Op token.
            '?' => {
                // v2.58: the geometric `?-` family (PG19 gram.y `Op`):
                // `?-|` (perpendicular) and `?-` (horizontal /
                // horizontally aligned). `-` is not in the generic
                // `?`-led operator-char set below, so without this
                // these split into `?` + `-` (+ `|`).
                if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] == '|' {
                    toks.push(Token::Op("?-|".to_string()));
                    i += 3;
                    continue;
                }
                if i + 1 < chars.len() && chars[i + 1] == '-' {
                    toks.push(Token::Op("?-".to_string()));
                    i += 2;
                    continue;
                }
                let start = i;
                i += 1;
                while i < chars.len()
                    && matches!(
                        chars[i],
                        '=' | '?' | '!' | '~' | '@' | '#' | '%' | '^' | '&' | '|'
                    )
                {
                    i += 1;
                }
                let op: String = chars[start..i].iter().collect();
                // v1.83: the jsonb existence operators get dedicated
                // tokens; every other `?`-led sequence stays a generic
                // Op (CREATE OPERATOR names).
                match op.as_str() {
                    "?" => toks.push(Token::Question),
                    "?|" => toks.push(Token::QuestionPipe),
                    "?&" => toks.push(Token::QuestionAmp),
                    _ => toks.push(Token::Op(op)),
                }
            }
            _ => return Err(err(format!("unexpected character '{}'", c))),
        }
    }
    toks.push(Token::EOF);
    Ok(toks)
}

/// A literal value as written in SQL.
#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Int(i64),
    BigInt(i64),   // v0.7: integer literals outside the int4 range
    SmallInt(i16), // v0.7: only via typed params/casts, never parsed
    Float(f64),
    /// Decimal literal text, e.g. `1.5`. Evaluates as float8 in expressions
    /// (v0.6 behavior) but INSERT coerces the exact text for numeric
    /// targets, so high-precision decimals don't round-trip through f64.
    Decimal(String),
    Real(f32),                        // v0.7: only via typed params/casts, never parsed
    Numeric(crate::storage::Numeric), // v0.7: only via typed params/casts
    /// A reference count controls the text, thus a literal that runs for
    /// each row makes a `Value::Text` with no copy.
    Text(Arc<str>),
    Bool(bool),
    Date(i32),        // v0.7: days since 1970-01-01
    Timestamp(i64),   // v0.7: micros since 1970-01-01 00:00:00 UTC
    Timestamptz(i64), // v0.7: micros since epoch, UTC
    // v1.86: the rest of the datetime family as parsed constants.
    Time(i64),        // micros since midnight
    TimeTz(i64, i32), // micros, offset seconds
    Interval(crate::datetime::Interval),
    Bytea(Vec<u8>), // v0.7
    Uuid([u8; 16]), // v0.7
    // v1.39: a validated `x'...'`/`b'...'` bit-string literal (PG19
    // `bit_in`); the marker's case was normalized by the lexer.
    BitString(crate::storage::BitString),
    Null,
}

impl Literal {
    pub fn type_name(&self) -> &'static str {
        match self {
            Literal::Int(_) => "integer",
            Literal::BigInt(_) => "bigint",
            Literal::SmallInt(_) => "smallint",
            Literal::Float(_) => "double precision",
            // v0.18: decimal literals are numeric, like PostgreSQL.
            Literal::Decimal(_) => "numeric",
            Literal::Real(_) => "real",
            Literal::Numeric(_) => "numeric",
            Literal::Text(_) => "text",
            Literal::Bool(_) => "boolean",
            Literal::Date(_) => "date",
            Literal::Timestamp(_) => "timestamp without time zone",
            Literal::Timestamptz(_) => "timestamp with time zone",
            Literal::Time(_) => "time without time zone", // v1.86
            Literal::TimeTz(..) => "time with time zone", // v1.86
            Literal::Interval(_) => "interval",           // v1.86
            Literal::Bytea(_) => "bytea",
            Literal::Uuid(_) => "uuid",
            Literal::BitString(_) => "bit", // v1.39
            Literal::Null => "unknown",
        }
    }

    /// Column type a bare literal projects as in `SELECT 1` (no FROM).
    pub fn col_type(&self) -> ColType {
        match self {
            Literal::Int(_) => ColType::Int,
            Literal::BigInt(_) => ColType::BigInt,
            Literal::SmallInt(_) => ColType::SmallInt,
            Literal::Float(_) => ColType::Float,
            // v0.18: decimal literals are numeric, like PostgreSQL.
            Literal::Decimal(_) => ColType::Numeric(None),
            Literal::Real(_) => ColType::Float4,
            Literal::Numeric(_) => ColType::Numeric(None),
            Literal::Text(_) => ColType::Text,
            Literal::Bool(_) => ColType::Bool,
            Literal::Date(_) => ColType::Date,
            Literal::Timestamp(_) => ColType::Timestamp,
            Literal::Timestamptz(_) => ColType::Timestamptz,
            Literal::Time(_) => ColType::Time,         // v1.86
            Literal::TimeTz(..) => ColType::TimeTz,    // v1.86
            Literal::Interval(_) => ColType::Interval, // v1.86
            Literal::Bytea(_) => ColType::Bytea,
            Literal::Uuid(_) => ColType::Uuid,
            Literal::BitString(_) => ColType::Bit, // v1.39
            // Postgres would say "unknown"; text is a fine stand-in.
            Literal::Null => ColType::Text,
        }
    }

    pub fn into_value(self) -> crate::storage::Value {
        use crate::storage::Value;
        match self {
            Literal::Int(i) => Value::Int(i),
            Literal::BigInt(i) => Value::BigInt(i),
            Literal::SmallInt(i) => Value::SmallInt(i),
            Literal::Float(f) => Value::Float(f),
            // v0.18: decimal literals are numeric, like PostgreSQL.
            // Absurd magnitudes that exceed i128 fall back to float8
            // (documented deviation: PG would keep arbitrary precision).
            Literal::Decimal(s) => match crate::storage::Numeric::parse(s.as_str()) {
                Ok(n) => Value::Numeric(n),
                Err(crate::storage::NumericParseError::Overflow) => {
                    Value::Float(s.parse().unwrap_or(f64::NAN))
                }
                Err(_) => Value::Float(f64::NAN),
            },
            Literal::Real(f) => Value::Float4(f),
            Literal::Numeric(n) => Value::Numeric(n),
            Literal::Text(s) => Value::text(s),
            Literal::Bool(b) => Value::Bool(b),
            Literal::Date(d) => Value::Date(d),
            Literal::Timestamp(m) => Value::Timestamp(m),
            Literal::Timestamptz(m) => Value::Timestamptz(m),
            Literal::Time(t) => Value::Time(t),           // v1.86
            Literal::TimeTz(t, o) => Value::TimeTz(t, o), // v1.86
            Literal::Interval(iv) => Value::Interval(iv), // v1.86
            Literal::Bytea(b) => Value::Bytea(b),
            Literal::Uuid(u) => Value::Uuid(u),
            Literal::BitString(b) => Value::BitString(b), // v1.39
            Literal::Null => Value::Null,
        }
    }
}

/// Comparison operators (v0.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// v0.81: `*=` — PG19 `record_image_eq` (byte-oriented identity for
    /// fast sorting/grouping; e.g. numeric `1.00` is NOT `*=` `1.0`).
    ImageEq,
}

/// v0.87: the operator in an `Expr::Quantified` — either a builtin
/// comparison or a user-defined operator name (e.g. `?=`).
#[derive(Clone, Debug, PartialEq)]
pub enum QuantOp {
    Cmp(CmpOp),
    User(String),
}

/// v0.87: `ANY`/`SOME` (existential) vs `ALL` (universal) quantification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuantKind {
    Any,
    All,
}

impl CmpOp {
    pub fn sql(&self) -> &'static str {
        match self {
            CmpOp::Eq => "=",
            CmpOp::Ne => "<>",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
            CmpOp::ImageEq => "*=",
        }
    }
}

/// Aggregate functions (v0.6; v0.7 adds StringAgg).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    StringAgg, // v0.7: string_agg(x, delim)
    BoolAnd,   // v0.64: bool_and(x)
    // v1.93: bit_and/bit_or/bit_xor (PG19 pg_aggregate.dat: int2/int4/
    // int8 and bit/varbit forms; the transition function is the scalar
    // bitwise operator, the result type is the argument type).
    BitAnd,
    BitOr,
    BitXor,
    // v0.64: variance/stddev. PG's `variance`/`stddev` are the sample
    // forms; `var_samp`/`stddev_samp` are coherent aliases and the
    // `_pop` forms are the population variants.
    VarianceSamp,
    VariancePop,
    StddevSamp,
    StddevPop,
    // v0.91: `array_agg(x)` — collect non-null inputs into a 1-D array
    // (multidimensional when the input is itself an array, like PG).
    ArrayAgg,
    // v1.84: JSON aggregates (json.c/jsonb.c). JsonObjectAgg and
    // JsonbObjectAgg take (key, value) — arg2 carries the value.
    JsonAgg,
    JsonbAgg,
    JsonObjectAgg,
    JsonbObjectAgg,
    // v2.42: xmlagg — concatenates the content of each non-null xml
    // input (declaration stripped), NULL when no non-null input.
    XmlAgg,
    // v1.90: SQL/JSON constructor aggregates (json.c). The value
    // argument rides wrapped in a `__jsonagg_opt` marker Func carrying
    // (format_json, null_on_null, unique, returning-spec) literals;
    // the agg/window collectors strip it before evaluation.
    // JsonObjectAggSql's key is `arg`, its (wrapped) value is `arg2`.
    JsonArrayAgg,
    JsonObjectAggSql,
    // v1.88: range aggregates (rangetypes.c): range_agg(anyrange) ->
    // anymultirange (also the multirange-input form), and
    // range_intersect_agg(anyrange) -> anyrange.
    RangeAgg,
    RangeIntersectAgg,
    // v2.41: bool_or (booland/boolor pair in PG19 pg_aggregate.dat);
    // `every` is a separate pg_proc entry folding like bool_and, told
    // apart only by the written name on the Agg node.
    BoolOr,
    // v2.41: any_value (PG19 nodeAgg.c): first non-null input value.
    AnyValue,
    // v2.41: PG19 float8 regression aggregates (float.c
    // float8_regr_accum state, 8 float8 slots). Two arguments (Y, X);
    // the second rides `arg2` like string_agg's delimiter.
    RegrCount,
    RegrAvgX,
    RegrAvgY,
    RegrSxx,
    RegrSyy,
    RegrSxy,
    RegrSlope,
    RegrIntercept,
    RegrR2,
    Corr,
    CovarPop,
    CovarSamp,
}

impl AggFunc {
    pub fn name(&self) -> &'static str {
        match self {
            AggFunc::Count => "count",
            AggFunc::Sum => "sum",
            AggFunc::Avg => "avg",
            AggFunc::Min => "min",
            AggFunc::Max => "max",
            AggFunc::StringAgg => "string_agg",
            AggFunc::BoolAnd => "bool_and",
            AggFunc::BitAnd => "bit_and",
            AggFunc::BitOr => "bit_or",
            AggFunc::BitXor => "bit_xor",
            AggFunc::VarianceSamp => "variance",
            AggFunc::VariancePop => "var_pop",
            AggFunc::StddevSamp => "stddev",
            AggFunc::StddevPop => "stddev_pop",
            AggFunc::ArrayAgg => "array_agg",
            AggFunc::JsonAgg => "json_agg",
            AggFunc::JsonbAgg => "jsonb_agg",
            AggFunc::JsonObjectAgg => "json_object_agg",
            AggFunc::JsonbObjectAgg => "jsonb_object_agg",
            AggFunc::XmlAgg => "xmlagg",
            AggFunc::JsonArrayAgg => "json_arrayagg",
            AggFunc::JsonObjectAggSql => "json_objectagg",
            AggFunc::RangeAgg => "range_agg",
            AggFunc::RangeIntersectAgg => "range_intersect_agg",
            AggFunc::BoolOr => "bool_or",
            AggFunc::AnyValue => "any_value",
            AggFunc::RegrCount => "regr_count",
            AggFunc::RegrAvgX => "regr_avgx",
            AggFunc::RegrAvgY => "regr_avgy",
            AggFunc::RegrSxx => "regr_sxx",
            AggFunc::RegrSyy => "regr_syy",
            AggFunc::RegrSxy => "regr_sxy",
            AggFunc::RegrSlope => "regr_slope",
            AggFunc::RegrIntercept => "regr_intercept",
            AggFunc::RegrR2 => "regr_r2",
            AggFunc::Corr => "corr",
            AggFunc::CovarPop => "covar_pop",
            AggFunc::CovarSamp => "covar_samp",
        }
    }
}

/// v1.30: PG19 ordered-set aggregates (`aggkind = 'o'` / `'h'` in
/// pg_aggregate.dat), called with `WITHIN GROUP (ORDER BY ...)`
/// (PG19 gram.y `within_group_clause`). `Rank` / `DenseRank` /
/// `PercentRank` / `CumeDist` are the hypothetical-set aggregates;
/// the window functions of the same names are the separate
/// `WindowFunc` variants (disambiguated by the WITHIN GROUP keyword).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderedSetAgg {
    PercentileCont,
    PercentileDisc,
    Mode,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
}

impl OrderedSetAgg {
    pub fn name(&self) -> &'static str {
        match self {
            OrderedSetAgg::PercentileCont => "percentile_cont",
            OrderedSetAgg::PercentileDisc => "percentile_disc",
            OrderedSetAgg::Mode => "mode",
            OrderedSetAgg::Rank => "rank",
            OrderedSetAgg::DenseRank => "dense_rank",
            OrderedSetAgg::PercentRank => "percent_rank",
            OrderedSetAgg::CumeDist => "cume_dist",
        }
    }

    /// PG19 `aggkind`: `'h'` for the hypothetical-set aggregates,
    /// `'o'` for the plain ordered-set ones (pg_aggregate.dat).
    pub fn is_hypothetical(&self) -> bool {
        matches!(
            self,
            OrderedSetAgg::Rank
                | OrderedSetAgg::DenseRank
                | OrderedSetAgg::PercentRank
                | OrderedSetAgg::CumeDist
        )
    }
}

/// v1.30: is `name` one of PG19's ordered-set aggregate names
/// (pg_aggregate.dat `aggkind = 'o'` / `'h'`)?
pub fn is_ordered_set_agg_name(name: &str) -> bool {
    matches!(
        name,
        "percentile_cont"
            | "percentile_disc"
            | "mode"
            | "rank"
            | "dense_rank"
            | "percent_rank"
            | "cume_dist"
    )
}

/// Binary arithmetic operators (v0.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,    // v0.7: `^` exponentiation
    BitAnd, // v0.25: `&`
    BitOr,  // v0.25: `|`
    BitXor, // v0.25: `#`
    Shl,    // v0.25: `<<`
    Shr,    // v0.25: `>>`
}

impl ArithOp {
    pub fn sql(&self) -> &'static str {
        match self {
            ArithOp::Add => "+",
            ArithOp::Sub => "-",
            ArithOp::Mul => "*",
            ArithOp::Div => "/",
            ArithOp::Mod => "%",
            ArithOp::Pow => "^",
            ArithOp::BitAnd => "&",
            ArithOp::BitOr => "|",
            ArithOp::BitXor => "#",
            ArithOp::Shl => "<<",
            ArithOp::Shr => ">>",
        }
    }
}

/// v1.82: JSON extraction operators (PG19 gram.y `Op` / `RIGHT_ARROW`,
/// implemented in `src/backend/utils/adt/jsonfuncs.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonOp {
    /// `->`: field/element as json.
    Arrow,
    /// `->>`: field/element as text.
    ArrowText,
    /// `#>`: path as json.
    HashArrow,
    /// `#>>`: path as text.
    HashArrowText,
    /// v1.83: `@>`: jsonb containment (bool).
    Contains,
    /// v1.83: `<@`: jsonb contained-by (bool).
    ContainedBy,
    /// v1.83: `?`: jsonb key/element existence (bool).
    Exists,
    /// v1.83: `?|`: jsonb existence, any (bool).
    ExistsAny,
    /// v1.83: `?&`: jsonb existence, all (bool).
    ExistsAll,
    /// v1.85: `@?`: jsonb @? jsonpath — path exists (bool).
    PathExists,
    /// v1.85: `@@`: jsonb @@ jsonpath — path predicate matches (bool).
    PathMatch,
    /// v1.88: `&&`: range/multirange overlap (bool). Shares the JsonOp
    /// expression node because it sits at the same gram.y Op precedence
    /// and has the same binary shape; evaluation dispatches on the
    /// operand values (ranges here, jsonb for the ops above).
    Overlaps,
    /// v1.91: `&<`: does not extend to the right of (range_overleft).
    OverLeft,
    /// v1.91: `&>`: does not extend to the left of (range_overright).
    OverRight,
    /// v1.91: `-|-`: adjacent to (range_adjacent).
    Adjacent,
    /// v2.38: `#-`: jsonb delete at path (jsonb_delete_path operator form).
    DeletePath,
}

impl JsonOp {
    pub fn sql(&self) -> &'static str {
        match self {
            JsonOp::Arrow => "->",
            JsonOp::ArrowText => "->>",
            JsonOp::HashArrow => "#>",
            JsonOp::HashArrowText => "#>>",
            JsonOp::Contains => "@>",
            JsonOp::ContainedBy => "<@",
            JsonOp::Exists => "?",
            JsonOp::ExistsAny => "?|",
            JsonOp::ExistsAll => "?&",
            JsonOp::PathExists => "@?",
            JsonOp::PathMatch => "@@",
            JsonOp::Overlaps => "&&",
            JsonOp::OverLeft => "&<",
            JsonOp::OverRight => "&>",
            JsonOp::Adjacent => "-|-",
            JsonOp::DeletePath => "#-",
        }
    }

    /// PG19 operator return types: `->`/`#>` return json, `->>`/`#>>`
    /// return text.
    pub fn returns_json(&self) -> bool {
        matches!(self, JsonOp::Arrow | JsonOp::HashArrow)
    }

    /// v1.83: the jsonb containment/existence family returns boolean.
    pub fn returns_bool(&self) -> bool {
        matches!(
            self,
            JsonOp::Contains
                | JsonOp::ContainedBy
                | JsonOp::Exists
                | JsonOp::ExistsAny
                | JsonOp::ExistsAll
                | JsonOp::PathExists
                | JsonOp::PathMatch
                | JsonOp::Overlaps
                | JsonOp::OverLeft
                | JsonOp::OverRight
                | JsonOp::Adjacent
        )
    }

    /// v1.82: name used in the constraint-expression s-encoding
    /// (`encode_expr_inner` / `SexprParser`), like the `arith` op names.
    /// The WAL recovery path decodes stored CHECK/domain expressions,
    /// so every encoded head must decode — v1.80's lesson.
    pub fn sexpr_name(&self) -> &'static str {
        match self {
            JsonOp::Arrow => "arrow",
            JsonOp::ArrowText => "arrowtext",
            JsonOp::HashArrow => "hasharrow",
            JsonOp::HashArrowText => "hasharrowtext",
            JsonOp::Contains => "contains",
            JsonOp::ContainedBy => "containedby",
            JsonOp::Exists => "exists",
            JsonOp::ExistsAny => "existsany",
            JsonOp::ExistsAll => "existsall",
            JsonOp::PathExists => "pathexists",
            JsonOp::PathMatch => "pathmatch",
            JsonOp::Overlaps => "overlaps",
            JsonOp::OverLeft => "overleft",
            JsonOp::OverRight => "overright",
            JsonOp::Adjacent => "adjacent",
            JsonOp::DeletePath => "deletepath",
        }
    }

    pub fn from_sexpr_name(s: &str) -> Option<JsonOp> {
        match s {
            "arrow" => Some(JsonOp::Arrow),
            "arrowtext" => Some(JsonOp::ArrowText),
            "hasharrow" => Some(JsonOp::HashArrow),
            "hasharrowtext" => Some(JsonOp::HashArrowText),
            "contains" => Some(JsonOp::Contains),
            "containedby" => Some(JsonOp::ContainedBy),
            "exists" => Some(JsonOp::Exists),
            "existsany" => Some(JsonOp::ExistsAny),
            "existsall" => Some(JsonOp::ExistsAll),
            "pathexists" => Some(JsonOp::PathExists),
            "pathmatch" => Some(JsonOp::PathMatch),
            "overlaps" => Some(JsonOp::Overlaps),
            "overleft" => Some(JsonOp::OverLeft),
            "overright" => Some(JsonOp::OverRight),
            "adjacent" => Some(JsonOp::Adjacent),
            "deletepath" => Some(JsonOp::DeletePath),
            _ => None,
        }
    }
}

/// A SELECT-list / WHERE / ON / HAVING expression (v0.6: full predicates,
/// qualified refs, aggregates, subqueries).
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Column {
        table: Option<String>,
        name: String,
    },
    /// Pre-resolved column position: `(scope frame, column index)` within one
    /// fixed scope shape. Never produced by the parser — the executor builds
    /// it once before a hot row-pair loop (JOIN ON) so per-row evaluation
    /// skips name resolution entirely. Evaluates exactly like the `Column`
    /// it was resolved from.
    ResolvedCol {
        frame: usize,
        idx: usize,
    },
    Literal(Literal),
    Param(u32), // 1-based $N; substituted with a Literal before execution
    /// v2.47: `WHERE CURRENT OF <cursor>` (PG19 CurrentOfExpr) — only
    /// ever the entire WHERE clause of an UPDATE / DELETE. The server
    /// resolves the cursor to a (table, ctid position) pair installed
    /// in a statement-scoped thread-local; the executor matches
    /// exactly that row. Never valid anywhere else.
    CurrentOf(String),
    /// v0.7: `+ - * / %` with Postgres-ish numeric promotion.
    Arith {
        op: ArithOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// v0.7: explicit cast, `x::type` or `CAST(x AS type)`.
    Cast {
        expr: Box<Expr>,
        to: ColType,
        /// v0.93: func-style cast spelling (`float8(x)`): PG19 names the
        /// output column after the type name as written. `None` for
        /// `x::type` / `CAST(x AS type)` syntax.
        written: Option<String>,
        /// v2.53: declared fractional-seconds precision when `to`
        /// is Timestamp/Timestamptz written with one
        /// (`x::timestamp(2)`): PG applies AdjustTimestampForTypmod
        /// in the cast. Captured from the parser's ts-typmod side
        /// channel; rewrite sites that rebuild a cast without
        /// re-parsing a type name leave it `None`.
        ts_typmod: Option<i32>,
    },
    /// v0.81: cast to a named composite type (`ROW(...)::t_rec`). The
    /// name is resolved against the type catalog at execution time
    /// (the parser is catalog-free); unknown names are 42704 there.
    CastNamed {
        expr: Box<Expr>,
        name: String,
    },
    /// v2.21: postfix `expr COLLATE name` (PG19 CollateClause /
    /// CollateExpr). The name is the collation's last component as
    /// written (schema qualification is dropped by the parser, like
    /// other bounded name handling); derivation strength EXPLICIT.
    Collate {
        expr: Box<Expr>,
        name: String,
    },
    /// v2.21: `COLLATION FOR (expr)` (PG19 pg_collation_for): the
    /// derived collation name of the operand as a text value, or
    /// NULL when the operand's type is unknown.
    CollationFor {
        expr: Box<Expr>,
    },
    // v1.86: `expr AT TIME ZONE zone` / `expr AT LOCAL` (zone None =
    // the session TimeZone). PG converts timestamp<->timestamptz.
    AtTimeZone {
        expr: Box<Expr>,
        zone: Option<Box<Expr>>,
    },
    /// v0.81: `ROW(a, b, ...)` row constructor. Evaluates to
    /// `Value::Record` with PG's `f1`, `f2`, ... field names.
    Row(Vec<Expr>),
    /// v0.81: composite field access, `(expr).field`. The base must
    /// evaluate to a `Value::Record`; unknown fields are 42703.
    FieldAccess {
        expr: Box<Expr>,
        field: String,
    },
    /// v0.7: `||` string concatenation.
    Concat(Box<Expr>, Box<Expr>),
    /// v1.82: JSON extraction operators `->`, `->>`, `#>`, `#>>`
    /// (PG19 gram.y `Op`/`RIGHT_ARROW`, jsonfuncs.c). Same precedence
    /// and left-associativity as `||`, like PG.
    JsonOp {
        op: JsonOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// v0.7: `[NOT] LIKE` / `[NOT] ILIKE`.
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        not: bool,
        ilike: bool,
        escape: Option<Box<Expr>>,
    },
    /// v0.68: POSIX regex match `~` / `!~` / `~*` / `!~*`
    /// (PG "other native operators" precedence).
    Regex {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        not: bool,
        case_insensitive: bool,
    },
    /// v0.7: `[NOT] BETWEEN low AND high`.
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        neg: bool,
    },
    /// v0.7: `IS [NOT] TRUE/FALSE/UNKNOWN`. `val: None` = UNKNOWN.
    IsBool {
        expr: Box<Expr>,
        neg: bool,
        val: Option<bool>,
    },
    /// v0.7: built-in scalar function call.
    Func {
        name: String,
        args: Vec<Expr>,
    },
    /// v0.95: `name => expr` named function argument (PG19). The parser
    /// produces this inside `Func.args`; the executor resolves it against
    /// the function signature before evaluation.
    NamedArg {
        name: String,
        expr: Box<Expr>,
    },
    /// v0.7: `extract(field FROM expr)`.
    Extract {
        field: String,
        from: Box<Expr>,
    },
    Cmp {
        op: CmpOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    BitNot(Box<Expr>), // v0.25: `~` bitwise NOT
    /// v0.53: unary minus as a first-class operator (PG19 gram.y gives
    /// `-`/`+` UMINUS precedence: tighter than `^`, looser than `::`).
    /// Type-preserving: `-smallint` stays smallint, unlike the old
    /// `0 - x` desugar which widened through integer.
    Neg(Box<Expr>),
    /// v0.55: `CASE [operand] WHEN k THEN r ... [ELSE e] END` (PG19
    /// gram.y: `CASE case_arg when_clause_list case_default END_P`).
    /// `operand` is `None` for the searched form. Each `whens` entry is
    /// `(condition-or-key, result)`.
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Box<Expr>, Box<Expr>)>,
        else_: Option<Box<Expr>>,
    },
    IsNull {
        expr: Box<Expr>,
        neg: bool,
    },
    /// v0.48: `a IS [NOT] DISTINCT FROM b` — the NULL-safe comparison
    /// (PG19 gram.y): NULLs compare equal, never unknown.
    IsDistinctFrom {
        left: Box<Expr>,
        right: Box<Expr>,
        neg: bool,
    },
    Agg {
        func: AggFunc,
        /// None = COUNT(*).
        arg: Option<Box<Expr>>,
        /// v0.7: DISTINCT inside the aggregate.
        distinct: bool,
        /// v0.7: second argument (string_agg's delimiter).
        arg2: Option<Box<Expr>>,
        /// v0.92: `ORDER BY` inside the aggregate call (PG19 docs
        /// §4.2.7: allowed in any aggregate; evaluated per input row
        /// before accumulation).
        agg_order_by: Vec<OrderTerm>,
        /// v1.29: `FILTER (WHERE ...)` (PG19 gram.y `filter_clause`):
        /// only input rows where this evaluates to TRUE feed the
        /// aggregate's transition. Groups are still formed from all
        /// rows; evaluated per input row in row scope.
        filter: Option<Box<Expr>>,
        /// v2.41: the aggregate name exactly as written (`var_samp`
        /// vs `variance`, `every` vs `bool_and`): PG names the output
        /// column after the written function name, but several
        /// spellings map to one `AggFunc`. Mirrors the v2.39
        /// `Expr::Window` field. `None` falls back to
        /// `AggFunc::name()`.
        written: Option<String>,
    },
    /// v1.30: PG19 ordered-set aggregate, e.g.
    /// `percentile_cont(0.5) WITHIN GROUP (ORDER BY x)` or
    /// `rank(5) WITHIN GROUP (ORDER BY x)` (PG19 gram.y
    /// `within_group_clause`). `direct_args` are the parenthesized
    /// arguments, evaluated once per group (PG19 nodeAgg.c evaluates
    /// them against the group's representative input tuple); the
    /// WITHIN GROUP sort keys are the aggregated args, sorted (with
    /// the terms' ASC/DESC and NULLS ordering) before the final
    /// function runs. `filter` is the v1.29 `FILTER (WHERE ...)`
    /// clause, applied to input rows before the sort.
    WithinGroup {
        func: OrderedSetAgg,
        direct_args: Vec<Expr>,
        within_order_by: Vec<OrderTerm>,
        filter: Option<Box<Expr>>,
    },
    /// `(SELECT ...)` used as a value: 0 rows -> NULL, >1 row -> 21000.
    ScalarSub(Box<SelectStmt>),
    /// v1.90: `JSON_ARRAY(<subquery> [FORMAT JSON] [RETURNING ...])`
    /// (PG19 JsonArrayQueryConstructor): PG desugars it to
    /// JSON_ARRAYAGG over the subquery with a COALESCE '[]', so zero
    /// rows yield the empty array (after RETURNING coercion, which is
    /// applied eagerly — an empty result still overflows varchar(1)).
    /// `ret` is the RETURNING spec text (builtin name with typmod, or
    /// a domain name); None = json. `ret_ty` is its resolved ColType
    /// when it is a plain builtin (used for static typing).
    JsonArraySubq {
        query: Box<SelectStmt>,
        format_json: bool,
        ret: Option<String>,
        ret_ty: Option<ColType>,
    },
    /// v0.77: `array(SELECT ...)` — ARRAY constructor with a subquery.
    /// Evaluates the subquery and returns the first column of each row
    /// as a PG array literal (e.g. `{1,2,3}`). Currently returned as
    /// Text; a proper array type is future work.
    ArraySubquery(Box<SelectStmt>),
    /// v0.79: `ARRAY[...]` constructor (PG19 `array_expr`). `nested`
    /// marks the `ARRAY[[...],[...]]` form whose elements are themselves
    /// bracketed arrays; an empty element list is the 42P08 "cannot
    /// determine type of empty array" error.
    ArrayCtor {
        elems: Vec<Expr>,
        nested: bool,
    },
    /// v0.79: array subscript (PG19 `A_Indices`). Adjacent bracket
    /// pairs are ONE multidimensional subscript operation (PG19
    /// gram.y / `transformIndirection`: "Adjacent A_Indices nodes
    /// have to be treated as a single multidimensional subscript
    /// operation"), so `a[i][j]` parses to a single node with
    /// `indices = [i, j]`, never nested subscripts. The result type
    /// is the element type; at execution PG19's `array_get_element`
    /// yields NULL unless the index count equals the array's
    /// dimensionality (a partial subscript is NULL, not a subarray).
    Subscript {
        array: Box<Expr>,
        indices: Vec<Expr>,
    },
    /// v0.79: array slice (PG19 `A_Indices` with `is_slice`). If any
    /// bracket in the chain is a slice, the whole chain is a slice
    /// operation (PG19 `array_subscript_transform`): a plain `[i]`
    /// in a slice chain becomes `[1:i]`. Either bound may be absent
    /// (`a[:2]`, `a[1:]`, `a[:]`); absent bounds default to the
    /// array's own bounds, and PG19's `array_get_slice` resets the
    /// result's lower bounds to 1.
    Slice {
        array: Box<Expr>,
        bounds: Vec<(Option<Box<Expr>>, Option<Box<Expr>>)>,
    },
    /// v0.73: PG19 whole-row Var (varattno = 0) — `tbl` or `tbl.*` in
    /// expression position, evaluating to a composite (record) value.
    WholeRow {
        qual: String,
    },
    /// `[NOT] IN (subquery)`. v0.87: `expr` may be an `Expr::Row` for
    /// row-wise `[NOT] IN (SELECT ...)` (PG19).
    InSub {
        expr: Box<Expr>,
        sub: Box<SelectStmt>,
        neg: bool,
    },
    /// v0.87: quantified comparison `expr op ANY|ALL|SOME (subquery)`
    /// (PG19) for operators beyond `= ANY`/`<> ALL` (which desugar to
    /// `InSub`). `left` may be an `Expr::Row` for row-wise quantification.
    /// `op` is a builtin `CmpOp` or a user-defined operator name.
    Quantified {
        left: Box<Expr>,
        op: QuantOp,
        quant: QuantKind,
        sub: Box<SelectStmt>,
    },
    /// v0.87: user-defined binary operator `left OP right` (PG19), e.g.
    /// `?=` from `CREATE OPERATOR`. Resolved at plan time by
    /// (name, leftarg, rightarg); evaluated by calling the operator's
    /// procedure.
    UserOp {
        op: String,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// `[NOT] EXISTS (subquery)`.
    Exists {
        sub: Box<SelectStmt>,
        neg: bool,
    },
    /// v0.10: `<func>(args) OVER (PARTITION BY ... ORDER BY ... frame)`.
    /// `wid` is a per-query window id assigned by the executor's pre-pass
    /// (the parser leaves it 0); identical window specs share one id.
    /// `distinct` is only meaningful for `Agg` funcs.
    Window {
        func: WindowFunc,
        args: Vec<Expr>,
        distinct: bool,
        partition_by: Vec<Expr>,
        order_by: Vec<OrderTerm>,
        frame: WindowFrame,
        wid: usize,
        /// v1.29: `FILTER (WHERE ...)` on a windowed aggregate (PG19
        /// parse_func.c keeps `wfunc->aggfilter`; only meaningful when
        /// `func` is `WindowFunc::Agg`).
        filter: Option<Box<Expr>>,
        /// v1.31: PG19 `opt_window_exclusion_clause` (`EXCLUDE ...`
        /// after the frame extent). Participates in window identity
        /// like `filter`.
        exclusion: FrameExclusion,
        /// v2.39: PG19 `null_treatment` (`RESPECT NULLS` / `IGNORE
        /// NULLS`, gram.y func_expr order: after FILTER, before OVER).
        /// Participates in window identity like `filter`.
        null_treatment: NullTreatment,
        /// v2.39: an unresolved named-window reference (`OVER w` /
        /// `OVER (w ...)`), merged against the query's WINDOW clause
        /// by the parser once the clause is seen (expressions are
        /// parsed before it). `None` once resolved — and for every
        /// window written with a full inline spec.
        win_ref: Option<WinRef>,
        /// v2.39: for `WindowFunc::Agg`, the aggregate name exactly as
        /// written (`var_samp` vs `variance`): PG names the output
        /// column after the written name, but both spellings map to
        /// one `AggFunc`. `None` falls back to `AggFunc::name()`.
        written: Option<String>,
    },
}

/// v2.39: PG19 `null_treatment` (gram.y): `IGNORE NULLS` makes
/// lead/lag/first_value/last_value/nth_value skip NULL inputs.
/// PG19 distinguishes an explicit `RESPECT NULLS` from no clause at
/// all (parse_func.c / nodeWindowAgg.c reject *any* treatment clause
/// on functions that don't accept one), so both written forms are
/// kept distinct from `Unspecified`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NullTreatment {
    #[default]
    Unspecified,
    Respect,
    Ignore,
}

/// v2.39: an unresolved reference to a named window from the query's
/// `WINDOW` clause. The `Expr::Window`'s own partition_by / order_by /
/// frame / exclusion fields hold the partial spec written inline;
/// the parser merges them with the referenced definition following
/// PG19 parse_clause.c `transformWindowDefinitions`.
#[derive(Clone, Debug, PartialEq)]
pub struct WinRef {
    /// The referenced window's name.
    pub name: String,
    /// True for the bare `OVER name` form (no parentheses): the only
    /// form that may inherit a frame clause from the referenced
    /// window (PG19: `OVER (name)` on a framed window is 42P20
    /// "cannot copy window ... because it has a frame clause").
    pub bare: bool,
    /// True when the inline spec wrote an explicit frame clause
    /// (ROWS/RANGE/GROUPS ...), as opposed to leaving the default.
    pub frame_specified: bool,
}

/// v0.10: window function kinds. `Agg` reuses the aggregate functions as
/// windowed aggregates (`sum(x) OVER (...)`).
#[derive(Clone, Debug, PartialEq)]
pub enum WindowFunc {
    RowNumber,
    Rank,
    DenseRank,
    /// v2.39: `percent_rank()` / `cume_dist()` as true window
    /// functions (PG19 pg_proc: they are also hypothetical-set
    /// aggregates; with OVER and no WITHIN GROUP they are window
    /// functions taking no direct arguments).
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    NthValue,
    Agg(AggFunc),
    /// v2.59: a name the parser cannot resolve (not a builtin window
    /// function, not a builtin scalar function) called with OVER —
    /// resolved at execution as a user-defined aggregate used as a
    /// window function (PG19 allows any aggregate with OVER). An
    /// unknown name fails 42883 at execution, like PG's catalog
    /// lookup.
    User(String),
}

/// v0.10: window frame. `Default` follows the Postgres rule: with ORDER BY
/// it is `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`, otherwise
/// `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING`.
/// v1.31: `Groups` (PG19 gram.y `GROUPS frame_extent`): bounds count
/// peer groups (rows indistinguishable by the window ORDER BY), not
/// physical rows.
#[derive(Clone, Debug, PartialEq)]
pub enum WindowFrame {
    Default,
    Rows { start: FrameBound, end: FrameBound },
    Range { start: FrameBound, end: FrameBound },
    Groups { start: FrameBound, end: FrameBound },
}

/// v1.31: PG19 `opt_window_exclusion_clause` — `EXCLUDE CURRENT ROW` /
/// `EXCLUDE GROUP` / `EXCLUDE TIES` / `EXCLUDE NO OTHERS` after the frame
/// extent. Absent and `EXCLUDE NO OTHERS` are both `NoOthers` (PG folds
/// them to "no exclusion bits").
#[derive(Clone, Debug, PartialEq, Default)]
pub enum FrameExclusion {
    #[default]
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

/// v0.10: one end of a window frame.
/// v2.39: PG19 gram.y `frame_bound` is `a_expr PRECEDING|FOLLOWING` —
/// the offset is a full expression (evaluated once per partition by
/// the executor; it must not contain variables of the query level,
/// PG19 parse_clause.c `checkExprIsVarFree`), not just an integer
/// literal.
#[derive(Clone, Debug, PartialEq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelectItem {
    All,
    /// `qualifier.*`
    AllOf(String),
    /// v2.35: `(expr).*` — composite-value star expansion (PG19
    /// gram.y target_el: `a_expr '.' '*'` where the a_expr is a
    /// parenthesized composite/row value). Expanded at describe and
    /// projection time from the value's rowtype fields.
    CompositeStar(Expr),
    Expr {
        expr: Expr,
        alias: Option<String>,
    },
}

/// v1.89: one SQL/JSON behavior clause (`<behavior> ON EMPTY|ON ERROR`)
/// in a JSON_TABLE column or at JSON_TABLE level. The kind encoding
/// matches the __sqljson_* desugar in exec/json.rs (0 ERROR, 1 NULL,
/// 2 DEFAULT expr, 3 EMPTY, 4 EMPTY ARRAY, 5 EMPTY OBJECT, 6 TRUE,
/// 7 FALSE) plus 8 UNKNOWN (JSON_TABLE / JSON_EXISTS only in PG19).
#[derive(Clone, Debug, PartialEq)]
pub struct JtBehavior {
    pub kind: i64,
    pub expr: Expr,
}

/// v1.89: a parsed `JSON_TABLE(...)` COLUMNS tree plus the table-level
/// ON ERROR behavior (PG19 gram.y JsonTable). Column and nested-path
/// names share one namespace with the root path name (kept in
/// `FromItem::Function` args as the path string; the optional root
/// path name is `path_name`).
#[derive(Clone, Debug, PartialEq)]
pub struct JsonTableSpec {
    pub path_name: Option<String>,
    pub columns: Vec<JtColumn>,
    /// Table-level ON ERROR: kinds 0 (ERROR), 3 (EMPTY), 4 (EMPTY
    /// ARRAY), 5 (EMPTY OBJECT) only; applies to the root path
    /// evaluation alone (PG does not propagate it to columns).
    pub on_error: JtBehavior,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JtColumn {
    /// `name FOR ORDINALITY` — 1-based position within the owning
    /// path's sequence; at most one per COLUMNS list (parser-enforced
    /// per PG's "only one FOR ORDINALITY column is allowed").
    Ordinality { name: String },
    /// `name type [FORMAT JSON] [PATH '...'] [wrapper] [quotes]
    /// [behavior ON EMPTY] [behavior ON ERROR]`. An omitted PATH is
    /// the implicit `$."<name>"` (PG19).
    Regular {
        name: String,
        ty: ColType,
        /// Written type name when `ty` is a named (composite/domain/
        /// user-range) type.
        named: Option<String>,
        /// Typmod for bit(n)/varbit(n) columns (ColType::Bit carries
        /// no typmod, so the length rides here).
        bit_len: Option<i32>,
        format_json: bool,
        path: String,
        /// 0 = WITHOUT (default), 1 = WITH UNCONDITIONAL,
        /// 2 = WITH CONDITIONAL.
        wrapper: i64,
        /// None = unspecified, Some(true) = KEEP QUOTES,
        /// Some(false) = OMIT QUOTES.
        quotes: Option<bool>,
        on_empty: JtBehavior,
        on_error: JtBehavior,
    },
    /// `name type EXISTS [PATH '...'] [behavior ON ERROR]` — the
    /// jsonpath EXISTS result converted from boolean to the column
    /// type (PG19 JsonExpr coercion rules).
    Exists {
        name: String,
        ty: ColType,
        named: Option<String>,
        bit_len: Option<i32>,
        path: String,
        on_error: JtBehavior,
    },
    /// `NESTED PATH '...' [AS name] COLUMNS (...)`.
    Nested {
        path: String,
        path_name: Option<String>,
        columns: Vec<JtColumn>,
    },
}

impl JsonTableSpec {
    /// The leaf (output) columns in PG output order: within each
    /// COLUMNS list, all plain columns (in written order) come before
    /// the nested subtrees' leaves (in written order), recursively.
    /// PG19 transforms a JsonTable node's columns exactly this way
    /// (the "parent columns appear before NESTED ones" regress case).
    pub fn flat_columns<'a>(&'a self, out: &mut Vec<&'a JtColumn>) {
        fn walk<'a>(cols: &'a [JtColumn], out: &mut Vec<&'a JtColumn>) {
            for c in cols {
                if !matches!(c, JtColumn::Nested { .. }) {
                    out.push(c);
                }
            }
            for c in cols {
                if let JtColumn::Nested { columns, .. } = c {
                    walk(columns, out);
                }
            }
        }
        walk(&self.columns, out);
    }
}

/// v2.13: one function entry of a `ROWS FROM(...)` list (PG19
/// gram.y rowsfrom_item): a function call plus its optional
/// per-function column definition list (`AS (name type, ...)` —
/// the only decoration the rowsfrom grammar allows).
#[derive(Clone, Debug, PartialEq)]
pub struct RowsFromPart {
    pub name: String,
    pub args: Vec<Expr>,
    pub col_aliases: Vec<String>,
    pub col_defs: Vec<(String, ColType, Option<String>)>,
}

/// v2.42: one XMLTABLE column (PG19 gram.y XmlTableColumn).
#[derive(Clone, Debug, PartialEq)]
pub enum XtColumn {
    /// `name FOR ORDINALITY` — 1-based row position.
    Ordinality { name: String },
    /// `name type [EXISTS] [PATH expr] [DEFAULT expr] [NOT NULL]`.
    Regular {
        name: String,
        ty: ColType,
        /// Written type name when `ty` is a named type.
        named: Option<String>,
        exists: bool,
        path: Option<Expr>,
        default: Option<Expr>,
        not_null: bool,
    },
}

/// v2.42: a parsed `XMLTABLE(...)` specification (PG19 gram.y
/// XmlTable): namespace bindings plus the COLUMNS list. The row path
/// and PASSING document ride in `FromItem::Function` args
/// ([rowpath, passing]).
#[derive(Clone, Debug, PartialEq)]
pub struct XmlTableSpec {
    /// (prefix, uri); prefix None = DEFAULT namespace.
    pub namespaces: Vec<(Option<String>, String)>,
    pub columns: Vec<XtColumn>,
}

/// A FROM source (v0.6).
#[derive(Clone, Debug, PartialEq)]
pub enum FromItem {
    Table {
        name: String,
        alias: Option<String>,
        /// v0.20: `FROM tbl [AS] x (a, b, c)` — column aliases rename the
        /// table's output columns positionally.
        col_aliases: Vec<String>,
        /// v0.96: `FROM ONLY tbl` — scan just the named table, excluding
        /// inheritance children (PG19; default scans include them).
        only: bool,
    },
    /// `(SELECT ...) [AS] alias` — the alias is required, like Postgres.
    /// v0.23: `[(cols)]` column aliases rename the subquery's output
    /// columns positionally (previously parsed but discarded).
    /// v1.10: `LATERAL (SELECT ...)` — the subquery may reference
    /// FROM items to its left and is evaluated once per left row
    /// (PG19 `LATERAL_P select_with_parens`, which also covers
    /// `LATERAL (VALUES ...)`).
    Derived {
        sub: Box<SelectStmt>,
        alias: String,
        col_aliases: Vec<String>,
        lateral: bool,
    },
    /// v0.14: `(VALUES (e, ...) [, ...]) [AS] alias` — PG names the
    /// columns `column1`, `column2`, ... when no column aliases are given.
    /// v0.21: `[(col, ...)]` column aliases.
    /// v1.10: `LATERAL (VALUES ...)` — row expressions may reference
    /// FROM items to the left (PG19 `select_with_parens` covers
    /// `VALUES`; PG's own regress suite uses this shape).
    Values {
        rows: Vec<Vec<Expr>>,
        alias: String,
        col_aliases: Vec<String>,
        lateral: bool,
    },
    /// v0.32: `func(args) [AS] alias [(cols)]` — set-returning table
    /// function. v0.46: a function whose args reference earlier FROM
    /// items is evaluated once per left row (implicit LATERAL, PG19).
    /// v0.87: explicit `LATERAL` before a table function is accepted
    /// (PG19); an uncorrelated function under explicit LATERAL is a
    /// plain cross join either way.
    Function {
        name: String,
        args: Vec<Expr>,
        alias: Option<String>,
        col_aliases: Vec<String>,
        /// v1.84: typed column definition list (`f(...) AS t (a int,
        /// b text)`) for record-returning functions; mutually
        /// exclusive with `col_aliases` (the parser commits to one
        /// reading of the parenthesized list). Entries are
        /// (column name, type, written type name when composite).
        col_defs: Vec<(String, ColType, Option<String>)>,
        lateral: bool,
        /// v1.89: the parsed COLUMNS tree when this item is a
        /// JSON_TABLE table function (name == "json_table"); `args`
        /// then holds [doc, path-text, vars]. None for every other
        /// table function.
        json_table: Option<Box<JsonTableSpec>>,
        /// v2.42: the parsed spec when this item is an XMLTABLE table
        /// function (name == "xmltable"); `args` then holds
        /// [rowpath, passing]. None for every other table function.
        xml_table: Option<Box<XmlTableSpec>>,
        /// v2.13: `WITH ORDINALITY` (PG19 gram.y func_table
        /// opt_ordinality, written before the alias clause): appends
        /// a bigint `ordinality` column (1-based) after the function's
        /// columns.
        ordinality: bool,
        /// v2.13: `ROWS FROM (f(...) [AS (coldefs)], ...)` — the
        /// zipped function list (PG19 gram.y rowsfrom_list). Empty
        /// for a plain single function item, which uses `name`/`args`
        /// directly; when non-empty, `name`/`args` are unused and
        /// each part carries its own optional column definition list.
        rows_from: Vec<RowsFromPart>,
    },
    Join {
        left: Box<FromItem>,
        kind: JoinKind,
        right: Box<FromItem>,
        /// None for CROSS JOIN.
        on: Option<Expr>,
        /// v0.20: `USING (cols)` — stored separately so the executor can
        /// build the equijoin condition and project the merged columns.
        using: Vec<String>,
        /// v0.20: `NATURAL` — resolved to USING on common columns at
        /// execution time (schemas not known at parse time).
        natural: bool,
        /// v0.23: `JOIN ... USING (cols) AS alias` — a USING-scoped alias
        /// exposing only the merged columns (the source tables stay
        /// visible). The `AS` keyword is required, like PostgreSQL.
        using_alias: Option<String>,
        /// v0.23: alias for a parenthesized joined table,
        /// `(a JOIN b ...) [AS] x [(cols)]` — hides the inner table names.
        alias: Option<String>,
        /// v0.23: positional column renames for a parenthesized join.
        col_aliases: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    /// v1.68: PG19 `JOIN_ANTI` (primnodes.h) — the anti-join produced by
    /// `convert_ANY_sublink_to_join` / `convert_EXISTS_sublink_to_join`
    /// (subselect.c) for `NOT IN` / `NOT EXISTS`. EXPLAIN renders it
    /// interpolated into the node label (`Hash Anti Join`, explain.c
    /// `ExplainNode`). Never produced by the SQL parser (there is no
    /// `ANTI JOIN` syntax); only by the EXPLAIN planner.
    Anti,
}

/// A full SELECT statement (v0.6).
#[derive(Clone, Debug, PartialEq)]
pub struct SelectStmt {
    /// v0.10: `WITH [RECURSIVE] ...` CTEs, in definition order.
    pub with: Vec<CteDef>,
    pub distinct: bool,
    /// v0.52: `SELECT DISTINCT ON (expr [, ...])` (PG19 gram.y
    /// DistinctClause). Empty when absent; mutually exclusive with
    /// `distinct` (the parser enforces it).
    pub distinct_on: Vec<Expr>,
    pub items: Vec<SelectItem>,
    pub from: Vec<FromItem>,
    pub where_: Option<Expr>,
    // v0.78: GROUP BY as a list of grouping sets (PG's grouping-set
    // syntax: `GROUP BY ()`, `ROLLUP`, `CUBE`, `GROUPING SETS`). A
    // plain `GROUP BY a, b` is one set `[[a, b]]`; empty when there is
    // no GROUP BY at all.
    pub group_by: Vec<Vec<Expr>>,
    // v0.78: true when the GROUP BY used grouping-set syntax (one of
    // `()`, `ROLLUP`, `CUBE`, `GROUPING SETS`, or `DISTINCT`). PG then
    // evaluates bare columns that are not in the current grouping set
    // as NULL; a plain GROUP BY instead raises 42803 for them.
    pub group_by_sets: bool,
    pub having: Option<Expr>,
    /// v2.39: the `WINDOW name AS (spec) [, ...]` clause (PG19
    /// gram.y `window_clause`, between HAVING and ORDER BY), with
    /// every definition already resolved against earlier ones.
    /// `OVER` references in the statement's expressions are merged
    /// against these by the parser, so the executor never sees them;
    /// the definitions are kept for fidelity (e.g. view definitions).
    pub window_defs: Vec<NamedWindow>,
    pub order_by: Vec<OrderTerm>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub for_update: bool,
    /// v1.96 finishing pass: ANY locking clause was written
    /// (FOR UPDATE / SHARE / KEY SHARE / NO KEY UPDATE). Distinct
    /// from `for_update`, which only the UPDATE-strength clauses
    /// set (RLS policy semantics); relation-level lock legality
    /// (e.g. matviews) keys on this flag.
    pub lock_clause: bool,
    /// v1.14: `FOR UPDATE OF tbl [, ...]` — the locking targets (PG19).
    /// Empty when absent or for bare `FOR UPDATE` (which locks all tables).
    pub for_update_of: Vec<String>,
    /// v0.44: set-operation root when this statement is the carrier of a
    /// `UNION` / `INTERSECT` / `EXCEPT` query. When `Some`, the fields
    /// above are empty/ignored and the query is `set_op`'s branches.
    /// `None` for plain SELECTs (zero behavior change).
    pub set_op: Option<Box<SetOpRoot>>,
    /// v1.54: PG19's dead rtable entries from `pull_up_simple_subquery`
    /// (prepjointree.c): a pulled-up subquery's RTE stays in the rtable
    /// (with `subquery = NULL`), so `es->rtable_size` — the EXPLAIN
    /// `useprefix` rule — counts it. The parser always sets 0; the
    /// EXPLAIN-path pullup sets the number of spliced Deriveds.
    /// Consulted only by PG-text rendering (`pg_rtable_size` call
    /// sites); never by execution.
    pub dead_rtes: usize,
}

/// v1.54: `AS [NOT] MATERIALIZED` CTE hint (PG12+, PG19 gram.y
/// `materialized` opt). Recorded by the parser; the planner's CTE-inlining
/// gate (`SS_process_ctes`) honors it. `Default` = no hint given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CteMaterialize {
    Default,
    Materialized,
    NotMaterialized,
}

/// v0.10: one Common Table Expression.
#[derive(Clone, Debug, PartialEq)]
pub struct CteDef {
    pub name: String,
    pub col_aliases: Vec<String>,
    pub body: CteBody,
    pub recursive: bool,
    /// v1.54: the `AS [NOT] MATERIALIZED` hint (`Default` when absent).
    pub materialized: CteMaterialize,
}

/// v0.44: an empty `SelectStmt` shell, used as the carrier of a
/// set-operation root (its query fields stay empty/ignored).
pub(crate) fn empty_select() -> SelectStmt {
    SelectStmt {
        with: Vec::new(),
        distinct: false,
        distinct_on: Vec::new(),
        items: Vec::new(),
        from: Vec::new(),
        where_: None,
        group_by: Vec::new(),
        group_by_sets: false,
        having: None,
        window_defs: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        for_update: false,
        lock_clause: false,
        for_update_of: Vec::new(),
        set_op: None,
        dead_rtes: 0,
    }
}

/// v0.44: set-operation kinds for `UNION` / `INTERSECT` / `EXCEPT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    Intersect,
    Except,
}

/// v0.44: one `OP [ALL | DISTINCT] <right-branch>` link in a set-operation
/// chain. The right branch is a full `SelectStmt`: it may itself carry a
/// `set_op` (how tighter-precedence `INTERSECT` nests) and its own
/// parenthesized `ORDER BY` / `LIMIT` / `OFFSET`.
#[derive(Clone, Debug, PartialEq)]
pub struct SetOpBranch {
    pub op: SetOpKind,
    pub all: bool,
    pub right: Box<SelectStmt>,
}

/// v0.44: root of a set operation (`SELECT ... UNION/INTERSECT/EXCEPT ...`).
/// Stored on a carrier `SelectStmt` via `SelectStmt::set_op`; the carrier's
/// own query fields (`items`, `from`, ...) are empty and ignored — the
/// branches below are the real queries. Chain links apply left-to-right;
/// `INTERSECT` binds tighter than `UNION`/`EXCEPT` (like Postgres), which
/// the parser achieves by nesting tighter ops inside the right branch.
#[derive(Clone, Debug, PartialEq)]
pub struct SetOpRoot {
    /// Leftmost branch.
    pub left: Box<SelectStmt>,
    /// `(op, all, right)` links, applied left-to-right.
    pub chain: Vec<SetOpBranch>,
    /// Trailing `ORDER BY` / `LIMIT` / `OFFSET`: apply to the combined
    /// result, like Postgres.
    pub order_by: Vec<OrderTerm>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// v0.10: a CTE body. Plain CTEs hold one SELECT; recursive CTEs hold the
/// `non_recursive UNION [ALL] recursive` pair (UNION elsewhere is not
/// supported in v0.10).
#[derive(Clone, Debug)]
pub enum CteBody {
    Simple(SelectStmt),
    Union {
        left: Box<SelectStmt>,
        right: Box<SelectStmt>,
        all: bool,
    },
    // v1.39: a data-modifying CTE body — `(INSERT/UPDATE/DELETE ...
    // [RETURNING ...])` (PG19 parse_cte.c). The DML runs when the CTE is
    // materialized; its RETURNING rows become the CTE's rows. An empty
    // RETURNING list means zero columns.
    Dml(Box<Stmt>),
}

// v1.39: manual PartialEq — `Stmt` does not implement PartialEq (several
// of its field types don't), so the derived impl cannot cover
// `CteBody::Dml`. DML bodies are never compared in this engine; two
// DML bodies compare unequal.
impl PartialEq for CteBody {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (CteBody::Simple(a), CteBody::Simple(b)) => a == b,
            (
                CteBody::Union {
                    left: a,
                    right: b,
                    all: c,
                },
                CteBody::Union {
                    left: d,
                    right: e,
                    all: f,
                },
            ) => a == d && b == e && c == f,
            _ => false,
        }
    }
}

/// v0.22: UPDATE/DELETE graduated to full predicate expressions (see
/// `Stmt::Update.where_`); the legacy `WHERE col = ...` condition list
/// is retired.

/// A value in an INSERT row: a literal, or a `$N` parameter placeholder
/// (v0.3: substituted with the bound value before execution).
#[derive(Clone, Debug, PartialEq)]
pub enum InsertValue {
    Lit(Literal),
    Param(u32),
    /// v0.9: the DEFAULT keyword in INSERT VALUES.
    Default,
    /// v0.24: a general expression in INSERT VALUES
    /// (e.g. `VALUES (repeat('x', 3))`).
    Expr(Expr),
}

/// v0.84: one target of an INSERT column list — a column name with
/// optional PG19 indirection (`f2[1]`, `f3.if2`, `f4[1].if2[1]`).
/// Empty `indirection` is a whole-column target.
#[derive(Clone, Debug, PartialEq)]
pub struct InsertTarget {
    pub name: String,
    pub indirection: Vec<InsertIndirection>,
}

/// v0.84: one indirection step on an INSERT target (PG19 gram.y
/// `opt_indirection` / `indirection_el`, restricted to what INSERT
/// targets can carry).
#[derive(Clone, Debug, PartialEq)]
pub enum InsertIndirection {
    /// `[e1][e2]...` — adjacent bracket pairs merge into ONE step with
    /// several indices (PG19: "Adjacent A_Indices nodes have to be
    /// treated as a single multidimensional subscript operation").
    Index(Vec<Expr>),
    /// `.field`
    Field(String),
    /// A slice chain `[l:u][...]` — v2.40: carries the bounds of the
    /// whole adjacent bracket chain (a plain index in the chain is
    /// stored as (e, e), PG19 assignment form). Executed via
    /// array_set_slice on the NULL base.
    Slice(Vec<(Option<Expr>, Option<Expr>)>),
}

/// One `ORDER BY` sort key: expression + direction + explicit NULL
/// placement (v0.7: `NULLS FIRST` / `NULLS LAST`).
#[derive(Clone, Debug, PartialEq)]
pub struct OrderTerm {
    pub expr: Expr,
    pub desc: bool,
    /// None = default (NULLS LAST for ASC, NULLS FIRST for DESC).
    pub nulls_first: Option<bool>,
}

/// v0.9: column DEFAULT. Stored parsed in memory; serialized to WAL /
/// checkpoints through the s-expression encoding (`encode_expr`).
#[derive(Clone, Debug, PartialEq)]
pub enum DefaultExpr {
    /// `DEFAULT <literal>`.
    Lit(Literal),
    /// `DEFAULT nextval('seq')` — recognized specially so the sequence
    /// dependency is visible and survives rewrites.
    Nextval(String),
    /// Any other default expression.
    Expr(Expr),
}

/// v0.65: which serial pseudo-type a column was declared with. PG's
/// serial/smallserial/bigserial are not true types: each one creates a
/// backing sequence `<table>_<column>_seq` (type-specific MAXVALUE per
/// PG19 sequence.c: 32767 / 2147483647 / 9223372036854775807), marks the
/// column NOT NULL, and defaults it to `nextval('<table>_<column>_seq')`.
/// An explicit DEFAULT is a 42601 parse-time error in PG19
/// ("multiple default values specified"), not an override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialKind {
    /// `serial` -> integer.
    Serial,
    /// `smallserial` -> smallint.
    SmallSerial,
    /// `bigserial` -> bigint.
    BigSerial,
}

/// v0.77: what a check-like constraint represents. ALTER-added NOT NULL
/// constraints are stored as `col IS NOT NULL` checks (so DROP
/// CONSTRAINT sees them); the kind marker — not the expression shape —
/// decides the 23502-vs-23514 classification in `check_row_constraints`,
/// so an ordinary user CHECK with an `IS NOT NULL` shape can't be
/// misclassified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckKind {
    /// An ordinary CHECK constraint (23514 on violation).
    Check,
    /// An ALTER-added NOT NULL constraint (23502 on violation).
    NotNull,
}

/// v0.9: a CHECK constraint (name + parsed expression).
#[derive(Clone, Debug, PartialEq)]
pub struct CheckDef {
    pub name: String,
    pub expr: Expr,
    /// v0.76: whether the constraint was added NOT VALID (existing rows
    /// were not validated at ALTER time). NOT VALID constraints are still
    /// enforced on new/updated rows by `check_row_constraints`, like PG19;
    /// the flag only skips the one-time existing-row scan.
    pub not_valid: bool,
    pub kind: CheckKind,
    /// v1.97: NO INHERIT not-null constraint (PG19). Only meaningful
    /// for kind == NotNull: such constraints do not propagate to
    /// inheritance children, and they block ADD PRIMARY KEY over
    /// the column like NOT VALID ones do.
    pub no_inherit: bool,
    /// v2.06: [NOT] ENFORCED (PG19 conenforced). Only meaningful for
    /// kind == Check: a non-enforced CHECK is catalogued, not evaluated.
    pub enforced: bool,
    /// v2.27: PG19 conislocal — the constraint has a local definition
    /// on this relation (as opposed to existing only by inheritance).
    /// The companion coninhcount is NOT stored: it is derived from the
    /// live parent links (see exec::locality). Partition children keep
    /// this false for inherited CHECK/UNIQUE/PK/FK copies even when a
    /// PARTITION OF element restated the definition (PG19 heap.c
    /// MergeWithExistingConstraint partition rule); NOT NULL entries
    /// created by a PARTITION OF element keep it true.
    pub is_local: bool,
}

/// v0.76: a NOT NULL column constraint added via ALTER TABLE
/// (`ADD CONSTRAINT name NOT NULL col [NOT VALID]`).
#[derive(Clone, Debug, PartialEq)]
pub struct NotNullDef {
    pub name: String,
    pub col: String,
    pub not_valid: bool,
    /// v1.97: declared NO INHERIT (PG19).
    pub no_inherit: bool,
}

/// v0.9: a PRIMARY KEY or UNIQUE constraint over column names.
#[derive(Clone, Debug, PartialEq)]
pub struct UniqueDef {
    pub name: String,
    pub cols: Vec<String>,
    /// v2.07: DEFERRABLE / INITIALLY DEFERRED (PG19 pg_constraint
    /// condeferrable / condeferred). A deferrable unique/PK whose
    /// current mode is deferred queues its DML violations and
    /// revalidates against the final image at COMMIT / SET
    /// CONSTRAINTS ... IMMEDIATE (see exec/deferred.rs).
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// v2.08: NULLS NOT DISTINCT (PG19 pg_index.indnullsnotdistinct on
    /// the backing index). Under the flag, NULL key parts compare
    /// EQUAL for uniqueness instead of never conflicting. Always false
    /// for PRIMARY KEY (the grammar has no null-treatment clause).
    pub nulls_not_distinct: bool,
    /// v2.27: PG19 conislocal (see CheckDef::is_local).
    pub is_local: bool,
    /// v2.29: INCLUDE columns of the backing covering index (PG19
    /// index_including): carried by the index, never keys.
    pub include: Vec<String>,
    /// v2.31: WITHOUT OVERLAPS (PG19): the last key column is a
    /// range/multirange compared with && (exclusion semantics,
    /// 23P01) instead of equality. Backed by a GiST exclusion index.
    pub without_overlaps: bool,
}

impl UniqueDef {
    /// A plain (non-deferrable) unique/PK definition.
    pub(crate) fn plain(name: String, cols: Vec<String>) -> Self {
        UniqueDef {
            name,
            cols,
            deferrable: false,
            initially_deferred: false,
            nulls_not_distinct: false,
            is_local: true,
            include: Vec::new(),
            without_overlaps: false,
        }
    }
}

/// v2.44: one element of an EXCLUDE constraint (PG19 IndexElem +
/// its exclusion operator): a column reference or a general
/// expression, with the operator text as written (`=`, `&&`, `-|-`,
/// ...). `sql` is the canonical source rendering captured at parse
/// time (tokens_to_sql), used for catalog deparse and as the
/// constraints-codec fallback when the s-expr expr codec cannot
/// represent the expression.
#[derive(Clone, Debug, PartialEq)]
pub struct ExclElem {
    pub expr: Expr,
    pub sql: String,
    pub op: String,
}

/// v2.44: an EXCLUDE constraint (PG19 contype 'x'). Backed by a
/// catalog-only index (IndexDef.exclusion) and enforced by the
/// scan-based pairwise check in exec::indexes, like WITHOUT
/// OVERLAPS. Exclusion constraints are never inherited.
#[derive(Clone, Debug, PartialEq)]
pub struct ExclDef {
    pub name: String,
    /// Access method as written, lowercased (`gist` default).
    pub method: String,
    pub elems: Vec<ExclElem>,
    /// INCLUDE columns of the backing index (never keys).
    pub include: Vec<String>,
    pub predicate: Option<Expr>,
    pub predicate_sql: Option<String>,
    pub deferrable: bool,
    pub initially_deferred: bool,
}

/// v0.9: referential actions for foreign keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FkAction {
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

/// v0.9: a FOREIGN KEY constraint (column names; resolved at execution).
#[derive(Clone, Debug, PartialEq)]
pub struct FkDef {
    pub name: String,
    /// Child column names.
    pub cols: Vec<String>,
    pub ref_table: String,
    /// Parent column names (empty = parent's primary key, resolved later).
    pub ref_cols: Vec<String>,
    pub on_delete: FkAction,
    pub on_update: FkAction,
    /// v2.15: ON DELETE SET NULL/DEFAULT (col, ...) column list
    /// (PG19 pg_constraint.confdelsetcols): when present, only the
    /// listed FK columns are set; `None` = all FK columns.
    pub on_delete_cols: Option<Vec<String>>,
    /// v2.15: ON UPDATE SET NULL/DEFAULT (col, ...) column list
    /// (confupdatsetcols — PG19 gram.y spells it for UPDATE too via
    /// the same fk action production; stored symmetrically).
    pub on_update_cols: Option<Vec<String>>,
    /// v2.06: MATCH FULL (any NULL in the key fails unless ALL are NULL).
    /// MATCH PARTIAL is parsed and treated as SIMPLE (see scope.md).
    pub match_full: bool,
    /// v2.06: DEFERRABLE / INITIALLY DEFERRED (PG19 pg_constraint
    /// condeferrable / condeferred).
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// v2.06: [NOT] ENFORCED (PG19 conenforced). A non-enforced FK is
    /// recorded in the catalog but never checked.
    pub enforced: bool,
    /// v2.06: added NOT VALID (PG19 convalidated == !not_valid):
    /// existing rows were not validated at ADD time.
    pub not_valid: bool,
    /// v2.27: PG19 conislocal (see CheckDef::is_local).
    pub is_local: bool,
    /// v2.31: PERIOD column on the referencing side (PG19
    /// fk_with_period): the child's range column whose value must be
    /// contained in the union of the referenced rows' period ranges.
    pub period_col: Option<String>,
    /// v2.31: PERIOD column on the referenced side (PG19
    /// pk_with_period): the WITHOUT OVERLAPS column of the
    /// referenced PK/UNIQUE.
    pub ref_period_col: Option<String>,
    /// v2.31: ON DELETE stayed NO ACTION (omitted or explicit);
    /// PERIOD FKs reject every other action (0A000).
    pub on_delete_no_action: bool,
    /// v2.31: same for ON UPDATE.
    pub on_update_no_action: bool,
    /// v2.55: PG19's referenced-side constraint clones
    /// (addFkRecurseReferenced): one pg_constraint row per partition
    /// of the referenced tree, all with conrelid = THIS table. Each
    /// entry is (referenced partition storage key, clone name,
    /// parent clone name) — the parent clone name is this FK's name
    /// for direct partitions of the referenced root, else the clone
    /// name assigned to the parent partition. Only the top
    /// (is_local) FK of a family carries these; maintained at FK
    /// creation and on ATTACH/DETACH of referenced partitions.
    pub ref_clones: Vec<(String, String, String)>,
}

/// v0.9: the full schema of a CREATE TABLE: columns plus constraints.
#[derive(Clone, Debug, PartialEq)]
pub struct TableDef {
    pub columns: Vec<(String, ColType)>,
    /// v0.81: named composite type per column, parallel to `columns`
    /// (`Some(name)` iff the column's `ColType` is `Composite`); resolved
    /// against the type catalog at execution time.
    pub composite_types: Vec<Option<String>>,
    /// v0.85: domain name per column, parallel to `columns`
    /// (`Some(d)` iff the column was declared with domain type `d`,
    /// possibly as `d[]`); resolved against the type catalog at
    /// execution time.
    pub domain_types: Vec<Option<String>>,
    /// v2.50: enum type name per column, parallel to `columns`
    /// (`Some(t)` iff the column was declared with enum type `t`,
    /// possibly as `t[]`); resolved against the type catalog at
    /// execution time, exactly like `domain_types`.
    pub enum_types: Vec<Option<String>>,
    /// v1.93: bit typmod per column, parallel to `columns`
    /// (`Some((n, varying))` for `bit(n)` / `bit varying(n)` columns;
    /// bare `bit` records `(1, false)`, unbounded varying records
    /// `None`). ColType::Bit is typmod-free, so the declared length
    /// travels here for INSERT-time enforcement (varbit.c).
    pub bit_typmods: Vec<Option<(i32, bool)>>,
    /// v2.53: timestamp precision per column, parallel to
    /// `columns` (`Some(p)` for `timestamp(p)` / `timestamptz(p)`
    /// columns). ColType::Timestamp/Timestamptz are typmod-free,
    /// so the declared precision travels here for INSERT-time
    /// rounding (PG's AdjustTimestampForTypmod at assignment).
    pub ts_typmods: Vec<Option<i32>>,
    /// v0.85: iff `domain_types[i]` is `Some` and the column was
    /// declared as `d[]` (array of domain): the domain applies per
    /// array element, not to the whole column value.
    pub domain_elem: Vec<bool>,
    pub not_null: Vec<bool>,
    /// v2.27: not-null locality parallel to `not_null`, carried only
    /// through the INHERITS merge in create_table_from_def (empty =
    /// unmaintained; Table::with_def then treats every not-null as
    /// local, the plain-CREATE truth).
    pub nn_local: Vec<bool>,
    /// v2.27: attribute locality parallel to `columns`, carried
    /// through the INHERITS / PARTITION OF merges like `nn_local`
    /// (empty = unmaintained; with_def then treats every column as
    /// local).
    pub att_local: Vec<bool>,
    pub defaults: Vec<Option<DefaultExpr>>,
    /// v0.65: per-column serial pseudo-type marker (parallel to
    /// `columns`). Exec creates the backing sequence (type-specific
    /// MAXVALUE, PG19 sequence.c) and wires `DEFAULT nextval(...)` for
    /// marked columns; an explicit DEFAULT is rejected with 42601.
    pub serial: Vec<Option<SerialKind>>,
    /// v0.41: raw `COMPRESSION` option per column, parallel to
    /// `columns` (`None` = not specified). Validated in exec.
    pub compression: Vec<Option<String>>,
    /// v0.72: per-column TOAST storage strategy override, parallel to
    /// `columns` (`None` = type default). Carries `LIKE ...
    /// INCLUDING STORAGE` copies from the source table's `col_storage`.
    pub storage: Vec<Option<u8>>,
    pub checks: Vec<CheckDef>,
    pub uniques: Vec<UniqueDef>,
    pub pkey: Option<UniqueDef>,
    pub fks: Vec<FkDef>,
    /// v2.44: EXCLUDE constraints (PG19 contype 'x').
    pub excls: Vec<ExclDef>,
    /// v2.03: generated columns, parallel to `columns`
    /// (`Some((expr, stored))`).
    pub gen_cols: Vec<Option<(Expr, bool)>>,
    /// v2.28: identity columns, parallel to `columns`
    /// (`Some(b'a')` = GENERATED ALWAYS, `Some(b'd')` = BY DEFAULT).
    pub identity: Vec<Option<u8>>,
    /// v2.28: sequence options per identity column, parallel to
    /// `columns` (consumed at exec to create the backing sequence).
    pub identity_opts: Vec<Option<SequenceOpts>>,
    /// v2.21: declared `COLLATE name` per column, parallel to
    /// `columns` (`None` = no explicit collation; the column then
    /// takes its domain's collation, else the database default).
    pub collations: Vec<Option<String>>,
    /// v2.16: CREATE UNLOGGED TABLE (PG19 relpersistence 'u').
    pub unlogged: bool,
    /// v0.69: declarative partitioning (`None` = ordinary table).
    pub partition: Option<PartitionDef>,
    /// v0.72: `LIKE` clauses, expanded at exec. PG19 option defaults
    /// (gram.y: a bare LIKE yields options = 0): column names/types are
    /// always copied, NOT NULL constraints are always copied, and every
    /// other kind (DEFAULTS, CONSTRAINTS, INDEXES, STORAGE, COMPRESSION,
    /// COMMENTS, STATISTICS, IDENTITY, GENERATED) is copied only with
    /// the matching INCLUDING option (or INCLUDING ALL).
    pub likes: Vec<LikeClause>,
    /// v0.72: `WITH (storage_parameter = value, ...)` reloptions
    /// (PG19). Recognized parameters are validated at exec; the rest
    /// are accepted and recorded.
    pub reloptions: Vec<(String, String)>,
    /// v0.77: `INHERITS (parent [, ...])` — table inheritance (PG19
    /// transformInhRelation). The child copies the parents' columns at
    /// CREATE time. Querying a parent does NOT yet include children's
    /// rows (no inheritance expansion in scans).
    pub inherits: Vec<String>,
    /// v0.96: table-constraint `NOT NULL` columns that named no local
    /// column (legal only with `INHERITS`); applied to the merged
    /// column list at exec, 42703 when still missing.
    pub deferred_not_null: Vec<(String, Option<String>, bool)>,
    /// v1.96: `CREATE TABLE name OF type_name` — a typed table whose
    /// columns come from the named composite type (expanded at exec).
    pub of_type: Option<String>,
    /// v2.28: the parsed `OF type ( element, ... )` list, carried to
    /// exec and validated against the type's fields there (PG19
    /// MergeAttributes: unknown column 42703, duplicate 42701,
    /// generated/identity elements 0A000). Valid options keep the
    /// historical ignore behavior at expansion.
    pub typed_elements: Vec<TableItem>,
    /// v2.26: `CREATE TABLE ... PARTITION OF parent ( <elements> )` —
    /// the OptTypedTableElementList, built by
    /// `build_partition_override_def` into a def whose columns are the
    /// named parent columns (types are placeholders; the parent's
    /// rowtype wins) and whose constraint fields carry the per-column
    /// overrides plus any table-constraint elements. Merged into the
    /// inherited def at exec (PG19 MergeAttributes). `None` when the
    /// statement named no element list.
    pub partition_overrides: Option<Box<TableDef>>,
}

/// v1.95: the command a row-level-security policy applies to
/// (PG19 `pg_policy.polcmd`: '*' ALL, 'r' SELECT, 'a' INSERT,
/// 'w' UPDATE, 'd' DELETE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyCmd {
    All,
    Select,
    Insert,
    Update,
    Delete,
}

impl PolicyCmd {
    pub fn chr(self) -> char {
        match self {
            PolicyCmd::All => '*',
            PolicyCmd::Select => 'r',
            PolicyCmd::Insert => 'a',
            PolicyCmd::Update => 'w',
            PolicyCmd::Delete => 'd',
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            PolicyCmd::All => "ALL",
            PolicyCmd::Select => "SELECT",
            PolicyCmd::Insert => "INSERT",
            PolicyCmd::Update => "UPDATE",
            PolicyCmd::Delete => "DELETE",
        }
    }
    pub fn from_name(s: &str) -> Option<PolicyCmd> {
        match s.to_ascii_lowercase().as_str() {
            "all" => Some(PolicyCmd::All),
            "select" => Some(PolicyCmd::Select),
            "insert" => Some(PolicyCmd::Insert),
            "update" => Some(PolicyCmd::Update),
            "delete" => Some(PolicyCmd::Delete),
            _ => None,
        }
    }
}

/// v1.95: one row-level-security policy (PG19 `pg_policy`), stored on
/// the table's catalog entry (`storage::Table.policies`) so it
/// versions, WAL-replays, and checkpoints with the table (via the
/// s-expr constraints codec). `roles` empty = TO PUBLIC (every role).
/// `using_expr` is the USING qual (visibility of existing rows);
/// `check_expr` is the WITH CHECK qual (validity of new rows), falling
/// back to `using_expr` at evaluation time when absent (PG19
/// rowsecurity.c `add_with_check_options`).
#[derive(Clone, Debug)]
pub struct PolicyDef {
    pub name: String,
    /// true = PERMISSIVE (the default), false = RESTRICTIVE.
    pub permissive: bool,
    pub cmd: PolicyCmd,
    pub roles: Vec<String>,
    pub using_expr: Option<Expr>,
    pub check_expr: Option<Expr>,
    /// v1.95: the source SQL of each expr, captured at parse time.
    /// The constraints codec persists policy exprs in this form
    /// whenever present: the s-expr expr codec cannot represent
    /// subqueries / aggregates (`(invalid)` catch-all), which ARE
    /// legal in policies. Decoded policies re-derive the AST with
    /// `parse_expr_str` and keep the text for re-encoding.
    pub using_sql: Option<String>,
    pub check_sql: Option<String>,
}

/// v0.69: `PARTITION BY` / `PARTITION OF` definition (PG19 partdef.c).
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionDef {
    /// Partitioning method.
    pub method: crate::storage::PartMethod,
    /// Partition key: column names or expressions, in order.
    pub keys: Vec<PartitionKeyDef>,
    /// For `PARTITION OF`: the parent table name.
    pub parent: Option<String>,
    /// For `PARTITION OF` / `ATTACH`: the bound (`None` for a
    /// partitioned root, or when the bound comes from ATTACH).
    pub bound: Option<PartBoundDef>,
}

/// v0.69: one `PARTITION BY` key: a column or a parenthesized expression.
/// v2.23: each key also carries the operator class named after it
/// (`a part_test_int4_ops`), `None` for the type's default class.
#[derive(Clone, Debug, PartialEq)]
pub enum PartitionKeyDef {
    Column(String, Option<String>),
    Expr(Expr, Option<String>),
}

/// v0.69: `FOR VALUES` bound as parsed (values still `Expr`s; exec
/// coerces them to the parent key column types).
#[derive(Clone, Debug, PartialEq)]
pub enum PartBoundDef {
    List(Vec<Expr>),
    Range {
        lower: Vec<RangeBoundDef>,
        upper: Vec<RangeBoundDef>,
    },
    Hash {
        modulus: u32,
        remainder: u32,
    },
    Default,
}

/// v0.69: one RANGE bound endpoint as parsed.
#[derive(Clone, Debug, PartialEq)]
pub enum RangeBoundDef {
    Min,
    Max,
    Val(Expr),
}

/// v0.9: ALTER TABLE actions.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterAction {
    /// v2.36: `OPTIONS (alter_generic_option_list)` on a foreign
    /// table (PG19 AT_AlterFdwOptions on OBJECT_FOREIGN_TABLE).
    ForeignOptions {
        options: Vec<FdwOpt>,
    },
    /// v2.36: `ALTER COLUMN c OPTIONS (alter_generic_option_list)`
    /// on a foreign table (per-column pg_attribute.attoptions).
    AlterColumnOptions {
        name: String,
        options: Vec<FdwOpt>,
    },
    AddColumn {
        name: String,
        /// v2.16: `ADD COLUMN IF NOT EXISTS` (PG19) — an existing
        /// column is a NOTICE-level skip instead of 42701.
        if_not_exists: bool,
        col_type: ColType,
        /// v1.96: the declared named (domain/composite) type, if any —
        /// drives the PG19 type-USAGE check at ADD COLUMN time.
        named_type: Option<String>,
        /// v1.93: declared bit typmod for a `bit(n)` / `bit varying(n)`
        /// column (see TableDef::bit_typmods).
        bit_typmod: Option<(i32, bool)>,
        not_null: bool,
        default: Option<DefaultExpr>,
        /// v0.65: serial pseudo-type marker; exec creates the backing
        /// sequence (type-specific MAXVALUE) and wires DEFAULT
        /// nextval(). An explicit DEFAULT is PG19's 42601
        /// ("multiple default values specified").
        serial: Option<SerialKind>,
        /// v0.41: raw `COMPRESSION` option (`None` = not specified).
        compression: Option<String>,
        /// v2.21: the added column's declared `COLLATE name`.
        collate: Option<String>,
        /// v2.28: `GENERATED {ALWAYS|BY DEFAULT} AS IDENTITY [(opts)]`
        /// on the added column: (always, sequence options).
        identity: Option<(bool, SequenceOpts)>,
        checks: Vec<CheckDef>,
        uniques: Vec<UniqueDef>,
        pkey: Option<UniqueDef>,
        fks: Vec<FkDef>,
        /// v2.36: foreign-table column OPTIONS on ADD COLUMN
        /// (empty for ordinary tables).
        fdw_options: Vec<FdwOpt>,
        /// v2.47: `GENERATED ALWAYS AS (expr) STORED|VIRTUAL` on the
        /// added column: (generation expression, stored flag).
        generated: Option<(Expr, bool)>,
    },
    DropColumn {
        name: String,
        cascade: bool,
        /// v2.16: `DROP COLUMN IF EXISTS` (PG19).
        if_exists: bool,
    },
    /// v1.97: `ALTER TABLE name VALIDATE CONSTRAINT cname` (PG19) —
    /// validates existing rows against a NOT VALID constraint and
    /// marks it valid.
    ValidateConstraint {
        name: String,
    },
    /// v2.14: `ALTER TABLE name {ENABLE|DISABLE} [ALWAYS|REPLICA]
    /// TRIGGER {name|ALL|USER}` (PG19 AT_EnableTrig/AT_DisableTrig
    /// family). `name` None means ALL (USER collapses to ALL: this
    /// engine has no internal/user trigger distinction beyond FK
    /// triggers, which are not stored TriggerDefs). `enable` selects
    /// the direction; ALWAYS/REPLICA modes collapse to plain enable.
    SetTriggerEnabled {
        name: Option<String>,
        /// Resulting pg_trigger.tgenabled: b'O' | b'A' | b'R' | b'D'.
        mode: u8,
    },
    /// v2.19: `ALTER TABLE name {ENABLE|DISABLE} [ALWAYS|REPLICA]
    /// RULE {name|ALL}` (PG19 AT_EnableRule/AT_DisableRule family).
    /// `name` None means ALL rules on the relation.
    SetRuleEnabled {
        name: Option<String>,
        /// Resulting pg_rewrite.ev_enabled: b'O' | b'A' | b'R' | b'D'.
        mode: u8,
    },
    AddConstraint {
        check: Option<CheckDef>,
        unique: Option<UniqueDef>,
        pkey: Option<UniqueDef>,
        fk: Option<FkDef>,
        // v0.76: NOT NULL column constraint.
        notnull: Option<NotNullDef>,
        // v2.44: EXCLUDE constraint.
        excl: Option<ExclDef>,
    },
    DropConstraint {
        name: String,
        cascade: bool,
        /// v2.16: `DROP CONSTRAINT IF EXISTS` (PG19).
        if_exists: bool,
    },
    /// v2.16: `ALTER TABLE name RENAME CONSTRAINT old TO new`
    /// (PG19 RenameStmt OBJECT_TABCONSTRAINT).
    RenameConstraint {
        old: String,
        new: String,
    },
    /// v2.16: `ALTER TABLE name SET SCHEMA new_schema` (PG19
    /// AlterObjectSchemaStmt). The engine is single-namespace:
    /// a qualified written name renames its storage-key prefix,
    /// an unqualified name only updates the obj_schema attribution
    /// (plus the find_table schema fallback).
    SetSchema {
        schema: String,
    },
    /// v2.16: `ALTER TABLE name SET {LOGGED|UNLOGGED}` (PG19
    /// AT_SetRelPersistence). Persistence is not modeled (no WAL
    /// replay distinction for table data), so this is validated
    /// and accepted.
    SetLogged {
        logged: bool,
    },
    /// v2.34: `ALTER TABLE name SET TABLESPACE ts` (PG19
    /// AT_SetTableSpace). Placement is not modeled; exec
    /// validates the tablespace name against the registry.
    SetTablespace {
        tablespace: String,
    },
    /// v2.16: `ALTER TABLE name CLUSTER ON index_name` /
    /// `SET WITHOUT CLUSTER` (PG19). The mark is recorded in
    /// Database::cluster_marks (runtime-only, like v1.96).
    ClusterOn {
        index: Option<String>,
    },
    /// v2.16: `ALTER TABLE name ALTER COLUMN c SET STATISTICS n`
    /// (PG19 AT_SetStatistics; -1 = planner default). Statistics
    /// are not consumed by the planner; validated + accepted.
    AlterColumnSetStatistics {
        name: String,
        target: i32,
    },
    /// v2.16: `ALTER COLUMN c SET (opt = val, ...)` /
    /// `RESET (opt, ...)` (PG19 AT_SetOptions / AT_ResetOptions
    /// for per-column reloptions like n_distinct). Accepted after
    /// column validation; the values are not modeled.
    AlterColumnSetOptions {
        name: String,
        options: Vec<(String, String)>,
        reset: bool,
    },
    /// v2.16: `ALTER TABLE name RESET (opt, ...)` (PG19
    /// AT_ResetRelOptions). Companion to SetRelOptions.
    ResetRelOptions {
        options: Vec<String>,
    },
    AlterColumnSetDefault {
        name: String,
        default: DefaultExpr,
    },
    /// v1.96: ALTER COLUMN c TYPE t [USING ...]. v1.96 finishing
    /// pass: the USING expression is stored and evaluated per row;
    /// without it values go through the assignment cast and the
    /// rewritten rows are revalidated (NOT NULL / CHECK / UNIQUE /
    /// domain), matching PG19's table rewrite.
    AlterColumnType {
        name: String,
        col_type: ColType,
        named_type: Option<String>,
        using_expr: Option<Expr>,
        /// v2.69: `TYPE t COLLATE c` / `SET DATA TYPE t COLLATE c`
        /// (PG19 opt_collate_clause on AT_AlterColumnType).
        collate: Option<String>,
    },
    /// v1.96: ALTER TABLE name OF TYPE type_name (typed-table
    /// association; validates USAGE + column shape match).
    OfType {
        type_name: String,
    },
    /// v2.54: ALTER TABLE name NOT OF (PG19 AT_NotOf — dissociates
    /// a typed table from its type; 42809 when not typed).
    NotOfType,
    AlterColumnDropDefault {
        name: String,
    },
    /// v2.03: ALTER COLUMN c SET NOT NULL / DROP NOT NULL (PG19
    /// AT_SetNotNull / AT_DropNotNull).
    AlterColumnSetNotNull {
        name: String,
    },
    AlterColumnDropNotNull {
        name: String,
    },
    /// v2.05: ALTER COLUMN c SET EXPRESSION AS (expr) (PG19
    /// AT_SetExpression) — replaces a generated column's expression.
    AlterColumnSetExpression {
        name: String,
        expr: Expr,
    },
    /// v2.05: ALTER COLUMN c DROP EXPRESSION [IF EXISTS] (PG19
    /// AT_DropExpression) — the column becomes a regular column,
    /// keeping its current values.
    AlterColumnDropExpression {
        name: String,
        if_exists: bool,
    },
    /// v2.28: `ALTER COLUMN c ADD GENERATED {ALWAYS|BY DEFAULT} AS
    /// IDENTITY [(opts)]` (PG19 AT_AddIdentity).
    AlterColumnAddIdentity {
        name: String,
        always: bool,
        opts: SequenceOpts,
    },
    /// v2.28: `ALTER COLUMN c DROP IDENTITY [IF EXISTS]` (PG19
    /// AT_DropIdentity).
    AlterColumnDropIdentity {
        name: String,
        if_exists: bool,
    },
    /// v2.28: `ALTER COLUMN c SET GENERATED {ALWAYS|BY DEFAULT}` and/or
    /// the identity sequence-option alters (`SET INCREMENT BY n`,
    /// `SET START WITH n`, `RESTART`, ...) chained in one phrase
    /// (PG19 AT_SetIdentity / AT_ResetIdentity / sequence alters).
    /// `generated` None = kind unchanged.
    AlterColumnSetIdentity {
        name: String,
        generated: Option<bool>,
        opts: SequenceOpts,
    },
    RenameColumn {
        old: String,
        new: String,
    },
    RenameTo {
        new_name: String,
    },
    /// v0.11: ALTER TABLE name OWNER TO role.
    OwnerTo {
        new_owner: String,
    },
    /// v0.37: ALTER TABLE name ALTER COLUMN col SET STORAGE mode.
    /// `mode` is the raw mode name (`plain`/`external`/`extended`/
    /// `main`/`default`); validated in exec against PG's rules.
    SetStorage {
        column: String,
        mode: String,
    },
    /// v0.41: ALTER TABLE name ALTER COLUMN col SET COMPRESSION
    /// method. `mode` is the raw method name (`pglz`/`lz4`/`default`);
    /// validated in exec against PG19's rules (0A000 on non-toastable
    /// types, 22023 on unknown methods).
    SetCompression {
        column: String,
        mode: String,
    },
    /// v0.37: ALTER TABLE name SET (opt = val, ...). Only
    /// `toast_tuple_target` is supported; anything else is 0A000.
    SetRelOptions {
        options: Vec<(String, String)>,
    },
    /// v0.69: `ALTER TABLE parent ATTACH PARTITION child FOR VALUES ...`.
    AttachPartition {
        child: String,
        bound: PartBoundDef,
    },
    /// v2.06: `ALTER TABLE parent DETACH PARTITION child
    /// [CONCURRENTLY|FINALIZE]` (PG19 ATExecDetachPartition).
    DetachPartition {
        child: String,
        /// 0 = plain, 1 = CONCURRENTLY, 2 = FINALIZE.
        mode: u8,
    },
    /// v2.06: `ALTER TABLE t ALTER CONSTRAINT c [NOT] DEFERRABLE /
    /// INITIALLY DEFERRED|IMMEDIATE / [NOT] ENFORCED` (PG19
    /// ATExecAlterConstraint). None = clause absent.
    AlterConstraint {
        name: String,
        deferrable: Option<bool>,
        initially_deferred: Option<bool>,
        enforced: Option<bool>,
        /// v2.43: PG19 AT_AlterConstraint inheritability — Some(true) =
        /// INHERIT, Some(false) = NO INHERIT (not-null constraints only).
        inherit: Option<bool>,
    },
    /// v2.06: `ALTER TABLE t ADD PRIMARY KEY USING INDEX idx` (PG19
    /// transformIndexConstraints): the unique index becomes the PK.
    AddPrimaryKeyUsingIndex {
        index: String,
        /// v2.49: the ADD CONSTRAINT name, if given (PG19 renames
        /// the index to it); None = the constraint takes the
        /// index's name.
        name: Option<String>,
    },
    /// v2.07: `ALTER TABLE t ADD UNIQUE USING INDEX idx` (PG19
    /// transformIndexConstraints): the unique index becomes a UNIQUE
    /// constraint named after the index.
    AddUniqueUsingIndex {
        index: String,
        /// v2.49: the ADD CONSTRAINT name, if given.
        name: Option<String>,
    },
    /// v0.96: `ALTER TABLE child INHERIT parent` (PG19 table inheritance).
    /// The parent must exist; every parent column must already exist in
    /// the child with an exactly matching type, and parent NOT NULL
    /// columns must be NOT NULL in the child (42804 otherwise). The
    /// link is recorded; columns are never added or reordered.
    Inherit {
        parent: String,
    },
    /// v0.96: `ALTER TABLE child NO INHERIT parent` — drops the
    /// inheritance link only; the child's columns and data are kept.
    /// A missing link is 42P01, like PostgreSQL.
    NoInherit {
        parent: String,
    },
    /// v1.95: `ALTER TABLE t ENABLE ROW LEVEL SECURITY` (PG19).
    EnableRowSecurity,
    /// v1.95: `ALTER TABLE t DISABLE ROW LEVEL SECURITY` (PG19).
    DisableRowSecurity,
    /// v1.95: `ALTER TABLE t FORCE ROW LEVEL SECURITY` (PG19).
    ForceRowSecurity,
    /// v1.95: `ALTER TABLE t NO FORCE ROW LEVEL SECURITY` (PG19).
    NoForceRowSecurity,
    /// v2.03: `ALTER TABLE t REPLICA IDENTITY {DEFAULT|FULL|NOTHING|
    /// USING INDEX name}` (PG19 ReplicaIdentityStmt).
    ReplicaIdentity {
        kind: ReplicaKind,
        index: Option<String>,
    },
}

/// v2.03: replica identity kind in ALTER TABLE (PG19).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicaKind {
    Default,
    Full,
    Nothing,
    Index,
}

/// v2.16: ALTER INDEX actions (PG19). Statistics targets,
/// reloptions and tablespace are catalog facts this engine does
/// not consume; they are validated and accepted. ATTACH PARTITION
/// links a child index to a partitioned parent index — the
/// engine's index registry is flat per table, so the link is
/// validated (both indexes exist, child's table is a partition
/// of the parent's table when that is recorded) and accepted.
/// v2.17: ALTER STATISTICS actions (PG19 AlterStatsStmt forms).
#[derive(Clone, Debug, PartialEq)]
pub enum AlterStatisticsAction {
    RenameTo { new_name: String },
    OwnerTo { owner: String },
    SetSchema { schema: String },
    SetStatistics { target: Option<i32> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterIndexAction {
    RenameTo { new_name: String },
    SetStatistics { column: u32, target: i32 },
    SetOptions { options: Vec<(String, String)> },
    ResetOptions { options: Vec<String> },
    SetTablespace { tablespace: String },
    AttachPartition { child: String },
}

/// v0.9: CREATE / ALTER SEQUENCE options. `None` = keep current value
/// (ALTER) or the Postgres default (CREATE).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SequenceOpts {
    /// v2.65: CREATE TEMP/TEMPORARY SEQUENCE (the sequence lives
    /// in the session's temp namespace; views over it are temp).
    pub temp: bool,
    /// v0.99: explicit `AS smallint | int | bigint` (PG19; default bigint).
    pub seq_type: Option<SeqType>,
    pub start: Option<i64>,
    pub increment: Option<i64>,
    pub min_value: Option<i64>,
    pub max_value: Option<i64>,
    /// v0.99: `NO MINVALUE` / `NO MAXVALUE` — reset to the type default
    /// (PG19 init_params). Distinct from `None` (keep current on ALTER).
    pub reset_min: bool,
    pub reset_max: bool,
    pub cycle: Option<bool>,
    pub restart: Option<i64>,
    /// v0.98: `CACHE n` (Postgres default 1).
    pub cache: Option<i64>,
    /// v0.98: `OWNED BY table.col` / `OWNED BY NONE`. `None` =
    /// unspecified (ALTER keeps the current owner link).
    pub owned_by: Option<OwnedBySpec>,
}

/// v0.99: explicit sequence data type (`AS smallint | int | bigint`,
/// PG19; anything else is 22023 "sequence type must be smallint,
/// integer, or bigint").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqType {
    SmallInt,
    Integer,
    BigInt,
}

impl SeqType {
    pub fn pg_name(self) -> &'static str {
        match self {
            SeqType::SmallInt => "smallint",
            SeqType::Integer => "integer",
            SeqType::BigInt => "bigint",
        }
    }
    pub fn min_value(self) -> i64 {
        match self {
            SeqType::SmallInt => i64::from(i16::MIN),
            SeqType::Integer => i64::from(i32::MIN),
            SeqType::BigInt => i64::MIN,
        }
    }
    pub fn max_value(self) -> i64 {
        match self {
            SeqType::SmallInt => i64::from(i16::MAX),
            SeqType::Integer => i64::from(i32::MAX),
            SeqType::BigInt => i64::MAX,
        }
    }
}

/// v0.98: `OWNED BY` target in CREATE/ALTER SEQUENCE (PG19
/// SequenceOptions / AlterSeqStmt).
#[derive(Clone, Debug, PartialEq)]
pub enum OwnedBySpec {
    Table { table: String, column: String },
    None_,
}

impl SequenceOpts {
    /// Bare `RESTART` (no WITH value) resets to the sequence's start.
    pub const RESTART_SENTINEL: i64 = i64::MIN;
}

// ---------------------------------------------------------------------------
// v0.9: parser-internal intermediate forms for CREATE TABLE.
// ---------------------------------------------------------------------------

/// One item inside `CREATE TABLE (...)`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TableItem {
    Col(ParsedColDef),
    TableCon(ParsedTableCon),
    /// v0.72: `LIKE source_table [like_option ...]` in a CREATE TABLE
    /// column list (PG19 §CREATE TABLE).
    Like(LikeClause),
}

/// v0.72: one `LIKE source_table [like_option ...]` clause. Each option
/// is `INCLUDING`/`EXCLUDING` + one of ALL/COMMENTS/CONSTRAINTS/
/// DEFAULTS/IDENTITY/INDEXES/STATISTICS/STORAGE/GENERATED.
#[derive(Clone, Debug, PartialEq)]
pub struct LikeClause {
    pub source: String,
    pub options: Vec<LikeOption>,
}

/// v0.72: a single `INCLUDING`/`EXCLUDING <kind>` LIKE option.
#[derive(Clone, Debug, PartialEq)]
pub struct LikeOption {
    pub including: bool,
    pub kind: LikeKind,
}

/// v0.72: the LIKE option kinds. PG19 defaults (gram.y: a bare LIKE
/// yields options = 0, i.e. every kind EXCLUDING): only the matching
/// INCLUDING option (or INCLUDING ALL) enables a kind. NOT NULL
/// constraints are copied regardless of options
/// (transformTableLikeClause: "regardless of options given").
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LikeKind {
    All,
    Comments,
    Compression,
    Constraints,
    Defaults,
    Identity,
    Indexes,
    Statistics,
    Storage,
    Generated,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedColDef {
    pub(crate) name: String,
    pub(crate) col_type: ColType,
    /// v1.93: declared bit typmod when `col_type == ColType::Bit`
    /// (`Some((n, varying))`; unbounded varying is `None`, bare `bit`
    /// is `(1, false)`), captured from the parser's bit-typmod side
    /// channel at column-parse time.
    pub(crate) bit_typmod: Option<(i32, bool)>,
    /// v2.53: declared fractional-seconds precision when
    /// `col_type` is Timestamp/Timestamptz, captured from the
    /// parser's ts-typmod side channel at column-parse time.
    pub(crate) ts_typmod: Option<i32>,
    /// v0.81: named composite type for `col_type == ColType::Composite`
    /// (`a t_rec`); resolved against the type catalog at execution time.
    pub(crate) composite_name: Option<String>,
    /// v0.65: serial pseudo-type marker, detected from the raw type
    /// name before it is resolved to a ColType.
    pub(crate) serial: Option<SerialKind>,
    /// v0.41: PG19 `opt_column_compression`: `COMPRESSION method` /
    /// `COMPRESSION DEFAULT` right after the type name. Raw name;
    /// validated in exec (`default` = no explicit method).
    pub(crate) compression: Option<String>,
    /// v2.69: the column's declared `STORAGE mode` (PG19
    /// opt_column_storage), resolved to a toast_storage byte by the
    /// parser (`default` = the type default). Before v2.69 the
    /// parser validated the mode and silently dropped it.
    pub(crate) storage: Option<u8>,
    /// v2.21: the column's declared `COLLATE name` (last component),
    /// when written. Validated for existence at exec (42704).
    pub(crate) collate: Option<String>,
    pub(crate) cons: Vec<ColCon>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ColCon {
    /// v2.27: carries the explicit `CONSTRAINT name`, if any —
    /// PG19 materializes a named not-null as a pg_constraint
    /// record under that name; an unnamed one is flag-only here
    /// (the catalog synthesizes `{table}_{col}_not_null`).
    NotNull(Option<String>),
    /// v1.97: column-level `NOT NULL NO INHERIT` (PG19).
    NotNullNoInherit,
    Null,
    /// v2.07: column UNIQUE with its ConstraintAttributeSpec results
    /// (deferrable, initially_deferred). v2.08: plus nulls_not_distinct.
    Unique(Option<String>, bool, bool, bool),
    /// v2.07: column PRIMARY KEY with ConstraintAttributeSpec results.
    PKey(Option<String>, bool, bool),
    Default(DefaultExpr),
    Check(Option<String>, Expr, bool, bool, bool),
    References {
        name: Option<String>,
        tail: ParsedFkTail,
    },
    /// v2.03: `GENERATED ALWAYS AS (expr) STORED|VIRTUAL`.
    Generated {
        expr: Expr,
        stored: bool,
    },
    /// v2.36: column `OPTIONS (...)` (PG19 foreign-table column
    /// options). Only legal on foreign tables; build_table_def
    /// strips it from the constraint stream and the foreign-table
    /// parser harvests it by column name. On plain CREATE TABLE it
    /// is rejected in build_table_def (42601-adjacent: PG's grammar
    /// does not admit it there).
    FdwOptions(Vec<FdwOpt>),
    /// v2.28: `GENERATED {ALWAYS|BY DEFAULT} AS IDENTITY [(seq opts)]`.
    /// `always` distinguishes GENERATED ALWAYS (pg_attribute
    /// attidentity 'a') from BY DEFAULT ('d'); `opts` are the
    /// parenthesized sequence options for the backing sequence.
    Identity {
        always: bool,
        opts: SequenceOpts,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ParsedTableCon {
    /// v2.07: table PRIMARY KEY (cols) + ConstraintAttributeSpec
    /// results (deferrable, initially_deferred). v2.31: trailing
    /// WITHOUT OVERLAPS flag.
    PKey(Option<String>, Vec<String>, bool, bool, Vec<String>, bool),
    /// v2.06: `PRIMARY KEY USING INDEX name` (ALTER ADD form).
    PKeyUsingIndex(Option<String>, String),
    /// v2.07: table UNIQUE (cols) + ConstraintAttributeSpec results.
    /// v2.08: plus nulls_not_distinct. v2.29: plus INCLUDE columns.
    /// v2.31: plus WITHOUT OVERLAPS flag.
    Unique(
        Option<String>,
        Vec<String>,
        bool,
        bool,
        bool,
        Vec<String>,
        bool,
    ),
    /// v2.07: `UNIQUE USING INDEX name` (ALTER ADD form).
    UniqueUsingIndex(Option<String>, String),
    /// v2.16: plus NO INHERIT (gram.y ConstraintAttributeSpec).
    Check(Option<String>, Expr, bool, bool, bool),
    Fk {
        name: Option<String>,
        cols: Vec<String>,
        tail: ParsedFkTail,
    },
    // v0.76: `NOT NULL col [NOT VALID]` (PG19 ALTER TABLE ADD CONSTRAINT).
    NotNull {
        name: Option<String>,
        col: String,
        not_valid: bool,
        /// v1.97: declared NO INHERIT (PG19).
        no_inherit: bool,
    },
    /// v2.44: `EXCLUDE [USING method] (elem WITH op [, ...]) ...`.
    /// The ExclDef's name field is empty here; the optional
    /// CONSTRAINT name rides in the first slot.
    Exclude(Option<String>, ExclDef),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedFkTail {
    pub(crate) ref_table: String,
    pub(crate) ref_cols: Vec<String>,
    pub(crate) on_delete: FkAction,
    pub(crate) on_update: FkAction,
    /// v2.15: SET NULL/DEFAULT column lists from the actions.
    pub(crate) on_delete_cols: Option<Vec<String>>,
    pub(crate) on_update_cols: Option<Vec<String>>,
    /// v2.06: MATCH FULL seen (MATCH PARTIAL/SIMPLE leave this false).
    pub(crate) match_full: bool,
    /// v2.06: ConstraintAttributeSpec results.
    pub(crate) deferrable: bool,
    pub(crate) initially_deferred: bool,
    pub(crate) enforced: bool,
    /// v2.06: trailing NOT VALID (ALTER ADD CONSTRAINT FK form).
    pub(crate) not_valid: bool,
    /// v2.31: PERIOD column on the referencing side, parsed from the
    /// FOREIGN KEY column list (not the tail proper, but carried here
    /// so every construction site moves it as one unit).
    pub(crate) period_col: Option<String>,
    /// v2.31: PERIOD column on the referenced side, from the
    /// REFERENCES column list.
    pub(crate) ref_period_col: Option<String>,
    /// v2.31: true when ON DELETE was omitted or explicitly NO
    /// ACTION (PG's default); PERIOD FKs reject every other action.
    pub(crate) on_delete_no_action: bool,
    /// v2.31: same for ON UPDATE.
    pub(crate) on_update_no_action: bool,
}

impl ParsedFkTail {
    /// v2.06: build an FkDef from this tail (single construction site
    /// for the attribute fields).
    pub(crate) fn into_fk(self, name: String, cols: Vec<String>) -> FkDef {
        FkDef {
            name,
            cols,
            ref_table: self.ref_table,
            ref_cols: self.ref_cols,
            on_delete: self.on_delete,
            on_update: self.on_update,
            on_delete_cols: self.on_delete_cols,
            on_update_cols: self.on_update_cols,
            match_full: self.match_full,
            deferrable: self.deferrable,
            initially_deferred: self.initially_deferred,
            enforced: self.enforced,
            not_valid: self.not_valid,
            is_local: true,
            period_col: self.period_col,
            ref_period_col: self.ref_period_col,
            on_delete_no_action: self.on_delete_no_action,
            on_update_no_action: self.on_update_no_action,
            ref_clones: Vec::new(),
        }
    }
}

/// Classify a DEFAULT expression into its stored form.
pub(crate) fn classify_default(e: Expr) -> Result<DefaultExpr, SqlError> {
    match e {
        Expr::Literal(l) => Ok(DefaultExpr::Lit(l)),
        Expr::Func { name, args } if name == "nextval" && args.len() == 1 => {
            match args.into_iter().next() {
                Some(Expr::Literal(Literal::Text(s))) => Ok(DefaultExpr::Nextval(s.to_string())),
                _ => Err(err(
                    "nextval() in DEFAULT requires a sequence name string literal".to_string(),
                )),
            }
        }
        other => Ok(DefaultExpr::Expr(other)),
    }
}

impl TableDef {
    pub(crate) fn empty() -> Self {
        TableDef {
            columns: Vec::new(),
            composite_types: Vec::new(),
            domain_types: Vec::new(),
            enum_types: Vec::new(),
            bit_typmods: Vec::new(),
            ts_typmods: Vec::new(),
            domain_elem: Vec::new(),
            not_null: Vec::new(),
            nn_local: Vec::new(),
            att_local: Vec::new(),
            defaults: Vec::new(),
            serial: Vec::new(),
            compression: Vec::new(),
            storage: Vec::new(),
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
            typed_elements: Vec::new(),
            gen_cols: Vec::new(),
            identity: Vec::new(),
            identity_opts: Vec::new(),
            collations: Vec::new(),
            unlogged: false,
            partition_overrides: None,
        }
    }
}

/// Resolve a parsed CREATE TABLE item list into a `TableDef`, assigning
/// Postgres-style automatic constraint names.

pub(crate) fn def_col_exists(def: &TableDef, n: &str) -> bool {
    def.columns.iter().any(|(c, _)| c == n)
}

/// v2.05: PG19 makeObjectName / ChooseConstraintName for an
/// auto-generated constraint name: truncate the base to 63 bytes
/// (NAMEDATALEN-1); on collision within the table, append 1, 2, ...
/// re-truncating the stem so the result stays within 63 bytes
/// (foreign_key.out: fktable2_..._charact_fkey then
/// fktable2_..._charac_fkey1). Explicit names keep the caller's
/// duplicate error.
pub(crate) fn choose_auto_name(def: &TableDef, base: &str) -> String {
    fn trunc(s: &str, n: usize) -> String {
        let mut out = String::new();
        for ch in s.chars() {
            if out.len() + ch.len_utf8() > n {
                break;
            }
            out.push(ch);
        }
        out
    }
    let cand = trunc(base, 63);
    if !def_constraint_name_exists(def, &cand) {
        return cand;
    }
    let mut k = 1;
    loop {
        let suffix = k.to_string();
        let cand = format!("{}{}", trunc(base, 63 - suffix.len()), suffix);
        if !def_constraint_name_exists(def, &cand) {
            return cand;
        }
        k += 1;
    }
}

/// v2.05: PG19 ChooseConstraintName for FOREIGN KEY constraints
/// (tablecmds.c ChooseForeignKeyConstraintNameAddition +
/// catalog.c makeObjectName): the name is
/// `{table}_{col1_col2_...}_fkey`; when it exceeds 63 bytes the
/// column addition is truncated (table and suffix stay intact);
/// on collision the retry appends 1, 2, ... to the "fkey" suffix
/// and re-truncates the addition (foreign_key.out:
/// fktable2_..._charact_fkey, then fktable2_..._charac_fkey1).
pub(crate) fn pg_fk_auto_name(
    table: &str,
    cols: &[String],
    taken: impl Fn(&str) -> bool,
) -> String {
    fn trunc(s: &str, n: usize) -> String {
        let mut out = String::new();
        for ch in s.chars() {
            if out.len() + ch.len_utf8() > n {
                break;
            }
            out.push(ch);
        }
        out
    }
    // v2.55: PG names constraints after the bare relation name —
    // a schema-qualified storage key must not leak into the name
    // ("fkpart1.fk_part_a_fkey" for fkpart1.fk_part's auto FK).
    let table = table.rsplit('.').next().unwrap_or(table);
    // The addition itself is capped at 63 chars by PG.
    let addition = trunc(&cols.join("_"), 63);
    let make = |suffix: &str| -> String {
        let name3 = format!("fkey{}", suffix);
        let budget = 63usize.saturating_sub(table.len() + 1 + name3.len() + 1);
        format!("{}_{}_{}", table, trunc(&addition, budget), name3)
    };
    let cand = make("");
    if !taken(&cand) {
        return cand;
    }
    let mut k = 1;
    loop {
        let cand = make(&k.to_string());
        if !taken(&cand) {
            return cand;
        }
        k += 1;
    }
}

pub(crate) fn def_constraint_name_exists(def: &TableDef, cname: &str) -> bool {
    def.uniques.iter().any(|u| u.name == cname)
        || def.checks.iter().any(|c| c.name == cname)
        || def.fks.iter().any(|f| f.name == cname)
        || def.excls.iter().any(|x| x.name == cname)
        || def.pkey.as_ref().map(|p| p.name == cname).unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
/// v2.31: PG19 parse_utilcmd.c WITHOUT OVERLAPS definition checks
/// that need only the TableDef: at least two columns (42601), the
/// last column exists (42703, PG's "named in key" wording), and —
/// when its type is a plain ColType — is a range/multirange (42804).
/// Domain- and named-type columns defer the type verdict to exec,
/// which resolves them against the type catalog.
pub(crate) fn validate_without_overlaps_def(
    def: &TableDef,
    cols: &[String],
) -> Result<(), SqlError> {
    if cols.len() < 2 {
        return Err(SqlError {
            message: "constraint using WITHOUT OVERLAPS needs at least two columns".to_string(),
            code: "42601",
        });
    }
    let last = cols.last().expect("len checked");
    match def.columns.iter().position(|(n, _)| n == last) {
        None => Err(SqlError {
            message: format!("column \"{}\" named in key does not exist", last),
            code: "42703",
        }),
        Some(i) => {
            let plain_ok = matches!(
                def.columns[i].1,
                crate::storage::ColType::Range(_) | crate::storage::ColType::Multirange(_)
            );
            let deferred = def
                .domain_types
                .get(i)
                .map(|d| d.is_some())
                .unwrap_or(false)
                || def
                    .composite_types
                    .get(i)
                    .map(|d| d.is_some())
                    .unwrap_or(false);
            if !plain_ok && !deferred {
                return Err(SqlError {
                    message: format!(
                        "column \"{}\" in WITHOUT OVERLAPS is not a range or multirange type",
                        last
                    ),
                    code: "42804",
                });
            }
            Ok(())
        }
    }
}

pub(crate) fn def_add_pkey(
    table: &str,
    def: &mut TableDef,
    name: Option<String>,
    cols: &[String],
    // v0.96: with `INHERITS`, columns may come from the parents; the
    // existence check and the NOT NULL marking are deferred to exec,
    // which validates against the merged column list.
    defer_col_check: bool,
    // v2.07: ConstraintAttributeSpec results.
    deferrable: bool,
    initially_deferred: bool,
    // v2.29: INCLUDE columns of the backing index.
    include: &[String],
    // v2.31: WITHOUT OVERLAPS flag.
    without_overlaps: bool,
) -> Result<(), SqlError> {
    if without_overlaps && !defer_col_check {
        validate_without_overlaps_def(def, cols)?;
    }
    if !defer_col_check {
        for c in cols.iter().chain(include.iter()) {
            if !def_col_exists(def, c) {
                return Err(err(format!("column \"{}\" does not exist", c)));
            }
        }
    }
    if def.pkey.is_some() {
        return Err(err("multiple primary keys for table".to_string()));
    }
    let cname = match &name {
        Some(n) => {
            if def_constraint_name_exists(def, n) {
                return Err(err(format!("constraint \"{}\" already exists", n)));
            }
            n.clone()
        }
        // v2.55: auto names use the bare relation name.
        None => choose_auto_name(
            def,
            &format!("{}_pkey", table.rsplit('.').next().unwrap_or(table)),
        ),
    };
    if !defer_col_check {
        for c in cols {
            let i = def.columns.iter().position(|(n, _)| n == c).unwrap();
            def.not_null[i] = true;
        }
    }
    def.pkey = Some(UniqueDef {
        name: cname,
        cols: cols.to_vec(),
        deferrable,
        initially_deferred,
        nulls_not_distinct: false,
        is_local: true,
        include: include.to_vec(),
        without_overlaps,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn def_add_unique(
    table: &str,
    def: &mut TableDef,
    name: Option<String>,
    cols: &[String],
    _col: &str,
    // v0.96: with `INHERITS`, columns may come from the parents; the
    // existence check is deferred to exec (see def_add_pkey).
    defer_col_check: bool,
    // v2.07: ConstraintAttributeSpec results.
    deferrable: bool,
    initially_deferred: bool,
    // v2.08: NULLS NOT DISTINCT (parsed before the column list).
    nulls_not_distinct: bool,
    // v2.29: INCLUDE columns of the backing index.
    include: &[String],
    // v2.31: WITHOUT OVERLAPS flag.
    without_overlaps: bool,
) -> Result<(), SqlError> {
    if without_overlaps && !defer_col_check {
        validate_without_overlaps_def(def, cols)?;
    }
    if !defer_col_check {
        for c in cols.iter().chain(include.iter()) {
            if !def_col_exists(def, c) {
                return Err(err(format!("column \"{}\" does not exist", c)));
            }
        }
    }
    let cname = match &name {
        Some(n) => {
            if def_constraint_name_exists(def, n) {
                return Err(err(format!("constraint \"{}\" already exists", n)));
            }
            n.clone()
        }
        // v2.29: PG's ChooseConstraintName for a covering unique
        // names key + INCLUDE columns (tbl_c1_c2_c3_c4_key).
        None => choose_auto_name(
            def,
            &format!(
                "{}_{}_key",
                table.rsplit('.').next().unwrap_or(table),
                cols.iter()
                    .chain(include.iter())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("_")
            ),
        ),
    };
    def.uniques.push(UniqueDef {
        name: cname,
        cols: cols.to_vec(),
        deferrable,
        initially_deferred,
        nulls_not_distinct,
        is_local: true,
        include: include.to_vec(),
        without_overlaps,
    });
    Ok(())
}

/// v2.44: the name an EXCLUDE element contributes to an
/// auto-generated constraint name (PG19 ChooseIndexName /
/// ChooseConstraintName): the column name for a plain column
/// element or a cast of one; `expr` for any other expression.
pub(crate) fn excl_elem_name_part(e: &Expr) -> String {
    match e {
        Expr::Column { name, .. } => name.clone(),
        Expr::Cast { expr, .. } | Expr::CastNamed { expr, .. } => excl_elem_name_part(expr),
        _ => "expr".to_string(),
    }
}

/// v2.44: add an EXCLUDE constraint to a CREATE TABLE def
/// (PG19 transformIndexConstraints / ChooseConstraintName:
/// `<table>_<elem parts joined by _>_excl`, collision-suffixed).
pub(crate) fn def_add_excl(
    table: &str,
    def: &mut TableDef,
    name: Option<String>,
    mut excl: ExclDef,
) -> Result<(), SqlError> {
    let cname = match &name {
        Some(n) => {
            if def_constraint_name_exists(def, n) {
                return Err(err(format!("constraint \"{}\" already exists", n)));
            }
            n.clone()
        }
        None => choose_auto_name(
            def,
            &format!(
                "{}_{}_excl",
                table.rsplit('.').next().unwrap_or(table),
                excl.elems
                    .iter()
                    .map(|e| excl_elem_name_part(&e.expr))
                    .collect::<Vec<_>>()
                    .join("_")
            ),
        ),
    };
    excl.name = cname;
    def.excls.push(excl);
    Ok(())
}

pub(crate) fn def_add_check(
    table: &str,
    def: &mut TableDef,
    name: Option<String>,
    e: Expr,
    col: &str,
    // v2.06: NOT VALID / NOT ENFORCED from the attribute tail.
    not_valid: bool,
    enforced: bool,
    // v2.10: with `INHERITS`, referenced columns may come from the
    // parents; the existence check is deferred to exec, which
    // validates against the merged column list (see def_add_pkey).
    defer_col_check: bool,
    // v2.16: NO INHERIT from the attribute tail (table-level form).
    no_inherit: bool,
) -> Result<(), SqlError> {
    let cname = match &name {
        Some(n) => {
            if def_constraint_name_exists(def, n) {
                return Err(err(format!("constraint \"{}\" already exists", n)));
            }
            n.clone()
        }
        None => choose_auto_name(
            def,
            &format!(
                "{}_{}_check",
                table.rsplit('.').next().unwrap_or(table),
                col
            ),
        ),
    };
    // CHECK expressions may only reference this table's columns.
    let mut refs = Vec::new();
    collect_col_refs(&e, &mut refs);
    for (qual, r) in refs {
        if let Some(q) = qual {
            return Err(err(format!(
                "qualified column reference \"{}.{}\" not allowed in CHECK",
                q, r
            )));
        }
        // v2.56: a bare reference to the table's own leaf name is
        // a whole-row variable, not a column (PG19 CHECK
        // (gtest20c IS NOT NULL)).
        if r.eq_ignore_ascii_case(table.rsplit('.').next().unwrap_or(table)) {
            continue;
        }
        if !defer_col_check && !def_col_exists(def, &r) {
            return Err(err(format!("column \"{}\" does not exist", r)));
        }
    }
    def.checks.push(CheckDef {
        name: cname,
        expr: e,
        // v2.43: PG19 transformCheckConstraints — initially_valid
        // is is_enforced: a NOT ENFORCED constraint starts life
        // NOT VALID (convalidated=false) until an ENFORCED flip
        // validates it.
        not_valid: not_valid || !enforced,
        kind: CheckKind::Check,
        no_inherit,
        enforced,
        is_local: true,
    });
    Ok(())
}

pub(crate) fn def_add_fk(
    table: &str,
    def: &mut TableDef,
    name: Option<String>,
    cols: &[String],
    tail: ParsedFkTail,
    // v0.96: with `INHERITS`, columns may come from the parents; the
    // existence check is deferred to exec (see def_add_pkey).
    defer_col_check: bool,
) -> Result<(), SqlError> {
    if !defer_col_check {
        for c in cols {
            if !def_col_exists(def, c) {
                return Err(err(format!("column \"{}\" does not exist", c)));
            }
        }
    }
    let cname = match &name {
        Some(n) => {
            if def_constraint_name_exists(def, n) {
                return Err(err(format!("constraint \"{}\" already exists", n)));
            }
            n.clone()
        }
        None => pg_fk_auto_name(table, cols, |n| def_constraint_name_exists(def, n)),
    };
    def.fks.push(tail.into_fk(cname, cols.to_vec()));
    Ok(())
}

/// v0.96: `inherits` (already parsed) relaxes two rules when non-empty:
/// a column list with no local columns is legal (parents supply them),
/// and table-constraint column references are validated against the
/// merged column list at exec instead of here.
pub(crate) fn build_table_def(
    table: &str,
    items: Vec<TableItem>,
    inherits: &[String],
) -> Result<TableDef, SqlError> {
    let mut def = TableDef::empty();
    // Pass 1: columns.
    for item in &items {
        if let TableItem::Col(c) = item {
            if def.columns.iter().any(|(n, _)| n == &c.name) {
                // v0.12: PostgreSQL reports duplicate_column (42701) here,
                // not a syntax error.
                return Err(err_duplicate(format!(
                    "column \"{}\" specified more than once",
                    c.name
                )));
            }
            def.columns.push((c.name.clone(), c.col_type.clone()));
            // v0.81: named composite type travels to exec for catalog
            // resolution.
            def.composite_types.push(c.composite_name.clone());
            // v1.93: the declared bit typmod travels alongside.
            def.bit_typmods.push(c.bit_typmod);
            // v2.53: the declared timestamp precision travels too.
            def.ts_typmods.push(c.ts_typmod);
            // v0.85: domain slots travel alongside; exec resolves the
            // named type to a domain (or not) and fills them in.
            def.domain_types.push(None);
            // v2.50: enum slots travel alongside the same way.
            def.enum_types.push(None);
            def.domain_elem.push(false);
            def.not_null.push(false);
            def.defaults.push(None);
            // v0.65: serial marker (with kind) travels to exec for
            // sequence creation.
            def.serial.push(c.serial);
            // v0.41: raw COMPRESSION option travels with the column.
            def.compression.push(c.compression.clone());
            // v0.72: LIKE ... INCLUDING STORAGE fills this at exec;
            // v2.69: the column's own declared STORAGE mode too.
            def.storage.push(c.storage);
            // v2.03: generated-column slot (filled in pass 2).
            def.gen_cols.push(None);
            // v2.28: identity slots (filled in pass 2).
            def.identity.push(None);
            def.identity_opts.push(None);
            // v2.21: declared column collation travels alongside.
            def.collations.push(c.collate.clone());
        }
    }
    // v0.72: a bare `(LIKE src)` list contributes its columns at exec;
    // only reject a list with neither columns nor LIKE clauses.
    // (Checked against the raw items: pass 2 below is what fills
    // def.likes.)
    // v0.74: zero-column tables (`CREATE TABLE t()`) are legal in
    // PostgreSQL; only a list that intended columns but produced none
    // (and no LIKE) is an error.
    let has_like = items.iter().any(|i| matches!(i, TableItem::Like(_)));
    if def.columns.is_empty() && !has_like && !items.is_empty() && inherits.is_empty() {
        return Err(err(
            "syntax error: table must have at least one column".to_string()
        ));
    }
    // Pass 2: constraints.
    for item in &items {
        match item {
            // v0.72: LIKE clauses are collected verbatim; exec expands
            // them against the source table (needs catalog access).
            TableItem::Like(lc) => {
                def.likes.push(lc.clone());
            }
            TableItem::Col(c) => {
                let i = def.columns.iter().position(|(n, _)| n == &c.name).unwrap();
                // v0.65: a serial column is implicitly NOT NULL (PG's
                // transformColumnDefinition). An explicit NULL conflicts.
                if c.serial.is_some() {
                    def.not_null[i] = true;
                }
                for con in &c.cons {
                    match con {
                        ColCon::NotNull(cname) => {
                            def.not_null[i] = true;
                            // v2.27: an explicitly named column-level
                            // NOT NULL materializes as a constraint
                            // record under that name (PG19), so DROP
                            // CONSTRAINT / pg_constraint see it.
                            if let Some(n) = cname {
                                if !def
                                    .checks
                                    .iter()
                                    .any(|x| x.kind == CheckKind::NotNull && x.name == *n)
                                {
                                    def.checks.push(CheckDef {
                                        name: n.clone(),
                                        expr: Expr::IsNull {
                                            expr: Box::new(Expr::Column {
                                                table: None,
                                                name: c.name.clone(),
                                            }),
                                            neg: true,
                                        },
                                        not_valid: false,
                                        kind: CheckKind::NotNull,
                                        no_inherit: false,
                                        enforced: true,
                                        is_local: true,
                                    });
                                }
                            }
                        }
                        ColCon::NotNullNoInherit => {
                            def.not_null[i] = true;
                            // v1.97: record the NO INHERIT not-null
                            // constraint as a first-class CheckDef
                            // (PG19 names it {table}_{col}_not_null)
                            // so later ADD PRIMARY KEY / ADD
                            // CONSTRAINT / SET NOT NULL can see it.
                            def.checks.push(CheckDef {
                                name: format!(
                                    "{}_{}_not_null",
                                    table.rsplit('.').next().unwrap_or(table),
                                    c.name
                                ),
                                expr: Expr::IsNull {
                                    expr: Box::new(Expr::Column {
                                        table: None,
                                        name: c.name.clone(),
                                    }),
                                    neg: true,
                                },
                                not_valid: false,
                                kind: CheckKind::NotNull,
                                no_inherit: true,
                                enforced: true,
                                is_local: true,
                            });
                        }
                        ColCon::Null => {
                            if c.serial.is_some() {
                                return Err(err(format!(
                                    "conflicting NULL/NOT NULL declarations for column \"{}\" of table \"{}\"",
                                    c.name, table
                                )));
                            }
                            def.not_null[i] = false
                        }
                        ColCon::Unique(n, df, idf, nnd) => def_add_unique(
                            table,
                            &mut def,
                            n.clone(),
                            std::slice::from_ref(&c.name),
                            &c.name,
                            false,
                            *df,
                            *idf,
                            *nnd,
                            &[],
                            false,
                        )?,
                        ColCon::PKey(n, df, idf) => def_add_pkey(
                            table,
                            &mut def,
                            n.clone(),
                            std::slice::from_ref(&c.name),
                            false,
                            *df,
                            *idf,
                            &[],
                            false,
                        )?,
                        ColCon::Default(d) => {
                            // v2.28: identity declared earlier in the
                            // clause list + DEFAULT (either order is
                            // PG's 42601).
                            if def.identity[i].is_some() {
                                return Err(SqlError {
                                    message: format!(
                                        "both default and identity specified for column \"{}\" of table \"{}\"",
                                        c.name, table
                                    ),
                                    code: "42601",
                                });
                            }
                            def.defaults[i] = Some(d.clone())
                        }
                        ColCon::Check(n, e, nv, enf, noinh) => def_add_check(
                            table,
                            &mut def,
                            n.clone(),
                            e.clone(),
                            &c.name,
                            *nv,
                            *enf,
                            !inherits.is_empty() || has_like,
                            *noinh,
                        )?,
                        ColCon::References { name: n, tail } => def_add_fk(
                            table,
                            &mut def,
                            n.clone(),
                            std::slice::from_ref(&c.name),
                            ParsedFkTail {
                                ref_table: tail.ref_table.clone(),
                                ref_cols: tail.ref_cols.clone(),
                                on_delete: tail.on_delete,
                                on_update: tail.on_update,
                                on_delete_cols: tail.on_delete_cols.clone(),
                                on_update_cols: tail.on_update_cols.clone(),
                                period_col: None,
                                ref_period_col: tail.ref_period_col.clone(),
                                on_delete_no_action: tail.on_delete_no_action,
                                on_update_no_action: tail.on_update_no_action,
                                match_full: tail.match_full,
                                deferrable: tail.deferrable,
                                initially_deferred: tail.initially_deferred,
                                enforced: tail.enforced,
                                not_valid: tail.not_valid,
                            },
                            false,
                        )?,
                        // v2.03: generated column definition.
                        ColCon::Generated { expr, stored } => {
                            def.gen_cols[i] = Some((expr.clone(), *stored))
                        }
                        // v2.36: foreign-table column OPTIONS ride
                        // the constraint stream only as a carrier;
                        // the foreign-table parser harvests them by
                        // column name before build_table_def runs on
                        // its stripped item list, so reaching this arm
                        // means a plain CREATE TABLE used them.
                        ColCon::FdwOptions(_) => {
                            return Err(SqlError {
                                message: "syntax error at or near \"OPTIONS\"".to_string(),
                                code: "42601",
                            });
                        }
                        // v2.28: identity columns (PG19
                        // parse_utilcmd.c transformColumnDefinition):
                        // integer-family type only, implicitly NOT
                        // NULL, mutually exclusive with DEFAULT /
                        // serial / generated expressions (42601).
                        ColCon::Identity { always, opts } => {
                            if c.serial.is_some() || def.defaults[i].is_some() {
                                return Err(SqlError {
                                    message: format!(
                                        "both default and identity specified for column \"{}\" of table \"{}\"",
                                        c.name, table
                                    ),
                                    code: "42601",
                                });
                            }
                            if def.gen_cols[i].is_some() {
                                return Err(SqlError {
                                    message: format!(
                                        "both identity and generation expression specified for column \"{}\"",
                                        c.name
                                    ),
                                    code: "42601",
                                });
                            }
                            if !matches!(
                                def.columns[i].1,
                                ColType::SmallInt | ColType::Int | ColType::BigInt
                            ) {
                                return Err(SqlError {
                                    message:
                                        "identity column type must be smallint, integer, or bigint"
                                            .to_string(),
                                    code: "42P16",
                                });
                            }
                            if c.cons.iter().any(|k| matches!(k, ColCon::Null)) {
                                return Err(err(format!(
                                    "conflicting NULL/NOT NULL declarations for column \"{}\" of table \"{}\"",
                                    c.name, table
                                )));
                            }
                            def.not_null[i] = true;
                            def.identity[i] = Some(if *always { b'a' } else { b'd' });
                            def.identity_opts[i] = Some(opts.clone());
                        }
                    }
                }
            }
            TableItem::TableCon(tc) => match tc {
                ParsedTableCon::PKeyUsingIndex(..) | ParsedTableCon::UniqueUsingIndex(..) => {
                    return Err(err(
                        "PRIMARY KEY / UNIQUE USING INDEX is only valid in ALTER TABLE".to_string(),
                    ));
                }
                ParsedTableCon::PKey(n, cols, df, idf, inc, wo) => def_add_pkey(
                    table,
                    &mut def,
                    n.clone(),
                    cols,
                    !inherits.is_empty() || has_like,
                    *df,
                    *idf,
                    inc,
                    *wo,
                )?,
                ParsedTableCon::Unique(n, cols, df, idf, nnd, inc, wo) => {
                    let first = cols[0].clone();
                    def_add_unique(
                        table,
                        &mut def,
                        n.clone(),
                        cols,
                        &first,
                        !inherits.is_empty() || has_like,
                        *df,
                        *idf,
                        *nnd,
                        inc,
                        *wo,
                    )?
                }
                ParsedTableCon::Check(n, e, nv, enf, noinh) => def_add_check(
                    table,
                    &mut def,
                    n.clone(),
                    e.clone(),
                    table,
                    *nv,
                    *enf,
                    !inherits.is_empty() || has_like,
                    *noinh,
                )?,
                // v0.76: `CONSTRAINT name NOT NULL col` in CREATE TABLE —
                // PG doesn't allow this syntax here, but we accept it by
                // marking the column NOT NULL (like a column constraint).
                ParsedTableCon::NotNull {
                    name: con_name,
                    col,
                    no_inherit,
                    ..
                } => {
                    if let Some(i) = def.columns.iter().position(|(n, _)| n == col) {
                        // v1.97: PG19 — the reverse conflict: a
                        // column-level NO INHERIT declaration plus an
                        // inheritable table-level NOT NULL on the
                        // same column is also a conflict.
                        if !*no_inherit {
                            let col_no_inherit = items.iter().any(|it| {
                                if let TableItem::Col(c) = it {
                                    c.name == *col
                                        && c.cons
                                            .iter()
                                            .any(|k| matches!(k, ColCon::NotNullNoInherit))
                                } else {
                                    false
                                }
                            });
                            if col_no_inherit {
                                return Err(err(format!(
                                    "conflicting NO INHERIT declaration for not-null constraint on column \\\"{}\\\"",
                                    col
                                )));
                            }
                        }
                        // v1.97: PG19 — a NO INHERIT not-null
                        // declaration conflicts with an inheritable
                        // one (plain NOT NULL or PRIMARY KEY) on the
                        // same column.
                        if *no_inherit {
                            let conflict = items.iter().any(|it| {
                                if let TableItem::Col(c) = it {
                                    c.name == *col
                                        && c.cons.iter().any(|k| {
                                            matches!(k, ColCon::NotNull(..) | ColCon::PKey(..))
                                        })
                                } else {
                                    false
                                }
                            });
                            if conflict {
                                return Err(err(format!(
                                    "conflicting NO INHERIT declaration for not-null constraint on column \"{}\"",
                                    col
                                )));
                            }
                            def.checks.push(CheckDef {
                                name: con_name.clone().unwrap_or_else(|| {
                                    format!(
                                        "{}_{}_not_null",
                                        table.rsplit('.').next().unwrap_or(table),
                                        col
                                    )
                                }),
                                expr: Expr::IsNull {
                                    expr: Box::new(Expr::Column {
                                        table: None,
                                        name: col.clone(),
                                    }),
                                    neg: true,
                                },
                                not_valid: false,
                                kind: CheckKind::NotNull,
                                no_inherit: true,
                                enforced: true,
                                is_local: true,
                            });
                        }
                        // v2.27: an explicitly named table-level
                        // NOT NULL materializes as a constraint
                        // record under that name (PG19), like the
                        // named column-level form.
                        if !*no_inherit {
                            if let Some(n) = con_name {
                                if !def
                                    .checks
                                    .iter()
                                    .any(|x| x.kind == CheckKind::NotNull && x.name == *n)
                                {
                                    def.checks.push(CheckDef {
                                        name: n.clone(),
                                        expr: Expr::IsNull {
                                            expr: Box::new(Expr::Column {
                                                table: None,
                                                name: col.clone(),
                                            }),
                                            neg: true,
                                        },
                                        not_valid: false,
                                        kind: CheckKind::NotNull,
                                        no_inherit: false,
                                        enforced: true,
                                        is_local: true,
                                    });
                                }
                            }
                        }
                        def.not_null[i] = true;
                    } else if inherits.is_empty() {
                        return Err(err(format!(
                            "syntax error: column \"{}\" of relation \"{}\" does not exist",
                            col, table
                        )));
                    } else {
                        // v0.96: with INHERITS the column may come from a
                        // parent; the NOT NULL is applied to the merged
                        // columns at exec.
                        def.deferred_not_null
                            .push((col.clone(), con_name.clone(), *no_inherit));
                    }
                }
                ParsedTableCon::Exclude(n, excl) => {
                    def_add_excl(table, &mut def, n.clone(), excl.clone())?
                }
                ParsedTableCon::Fk {
                    name: n,
                    cols,
                    tail,
                } => def_add_fk(
                    table,
                    &mut def,
                    n.clone(),
                    cols,
                    ParsedFkTail {
                        ref_table: tail.ref_table.clone(),
                        ref_cols: tail.ref_cols.clone(),
                        on_delete: tail.on_delete,
                        on_update: tail.on_update,
                        on_delete_cols: tail.on_delete_cols.clone(),
                        period_col: tail.period_col.clone(),
                        ref_period_col: tail.ref_period_col.clone(),
                        on_delete_no_action: tail.on_delete_no_action,
                        on_update_no_action: tail.on_update_no_action,
                        on_update_cols: tail.on_update_cols.clone(),
                        match_full: tail.match_full,
                        deferrable: tail.deferrable,
                        initially_deferred: tail.initially_deferred,
                        enforced: tail.enforced,
                        not_valid: tail.not_valid,
                    },
                    !inherits.is_empty() || has_like,
                )?,
            },
        }
    }
    Ok(def)
}

/// v2.26: build the override def for a `PARTITION OF` element list
/// (PG19 gram.y OptTypedTableElementList: columnOptions and
/// TableConstraints naming PARENT columns; there are no type names).
/// Reuses `build_table_def` with a non-empty placeholder `inherits`
/// so every column-existence check defers to the exec merge against
/// the parent's rowtype (and a table-constraint-only list is legal).
/// The one context-specific rule applied here is PG19's blanket
/// rejection of identity in a partition (parse_utilcmd.c
/// transformCreateStmt): 0A000 "identity columns are not supported
/// on partitions" — it precedes the MergeAttributes checks.
pub(crate) fn build_partition_override_def(
    table: &str,
    items: Vec<TableItem>,
) -> Result<TableDef, SqlError> {
    for item in &items {
        if let TableItem::Col(c) = item {
            if c.cons.iter().any(|k| matches!(k, ColCon::Identity { .. })) {
                return Err(SqlError {
                    message: "identity columns are not supported on partitions".to_string(),
                    code: "0A000",
                });
            }
        }
    }
    build_table_def(table, items, &[String::new()])
}

/// Collect `(qualifier, name)` of every column reference in an expression.
/// v2.27: the single column a NOT NULL constraint expression
/// (`col IS NOT NULL`) constrains, if the expression has that shape.
pub fn check_expr_column(e: &Expr) -> Option<String> {
    let mut refs = Vec::new();
    collect_col_refs(e, &mut refs);
    refs.into_iter().next().map(|(_, n)| n)
}

pub(crate) fn collect_col_refs(e: &Expr, out: &mut Vec<(Option<String>, String)>) {
    match e {
        // v0.95: named args are transparent to inspection.
        Expr::NamedArg { expr, .. } => collect_col_refs(expr, out),
        // v2.47: a cursor name is not a column reference.
        Expr::CurrentOf(_) => {}
        Expr::Column { table, name } => out.push((table.clone(), name.clone())),
        // v0.73: a whole-row ref depends on every column of the range.
        Expr::WholeRow { qual } => out.push((Some(qual.clone()), "*".to_string())),
        Expr::Arith { left, right, .. } => {
            collect_col_refs(left, out);
            collect_col_refs(right, out);
        }
        Expr::Cast { expr, .. } => collect_col_refs(expr, out),
        // v0.81: composite expressions — recurse into sub-expressions.
        Expr::CastNamed { expr, .. } => collect_col_refs(expr, out),
        // v2.21: COLLATE / COLLATION FOR are transparent wrappers.
        Expr::Collate { expr, .. } | Expr::CollationFor { expr } => collect_col_refs(expr, out),
        // v1.86: AT TIME ZONE depends on both operands.
        Expr::AtTimeZone { expr, zone } => {
            collect_col_refs(expr, out);
            if let Some(z) = zone {
                collect_col_refs(z, out);
            }
        }
        Expr::Row(elems) => {
            for e in elems {
                collect_col_refs(e, out);
            }
        }
        Expr::FieldAccess { expr, .. } => collect_col_refs(expr, out),
        Expr::Concat(a, b) | Expr::And(a, b) | Expr::Or(a, b) => {
            collect_col_refs(a, out);
            collect_col_refs(b, out);
        }
        Expr::JsonOp { left, right, .. } => {
            collect_col_refs(left, out);
            collect_col_refs(right, out);
        }
        Expr::Not(a) => collect_col_refs(a, out),
        Expr::BitNot(a) => collect_col_refs(a, out),
        Expr::Neg(a) => collect_col_refs(a, out),
        // v0.55: CASE — collect from every arm.
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                collect_col_refs(o, out);
            }
            for (k, r) in whens {
                collect_col_refs(k, out);
                collect_col_refs(r, out);
            }
            if let Some(e) = else_ {
                collect_col_refs(e, out);
            }
        }
        Expr::Like { expr, pattern, .. } => {
            collect_col_refs(expr, out);
            collect_col_refs(pattern, out);
        }
        // v0.68: regex match visits both operands like LIKE.
        Expr::Regex { expr, pattern, .. } => {
            collect_col_refs(expr, out);
            collect_col_refs(pattern, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_col_refs(expr, out);
            collect_col_refs(low, out);
            collect_col_refs(high, out);
        }
        Expr::IsBool { expr, .. } | Expr::IsNull { expr, .. } => collect_col_refs(expr, out),
        Expr::IsDistinctFrom { left, right, .. } => {
            collect_col_refs(left, out);
            collect_col_refs(right, out);
        }
        Expr::Extract { from, .. } => collect_col_refs(from, out),
        Expr::Cmp { left, right, .. } => {
            collect_col_refs(left, out);
            collect_col_refs(right, out);
        }
        Expr::Func { args, .. } => {
            for a in args {
                collect_col_refs(a, out);
            }
        }
        Expr::Literal(_)
        | Expr::Param(_)
        | Expr::Agg { .. }
        | Expr::WithinGroup { .. }
        | Expr::ScalarSub(_)
        | Expr::JsonArraySubq { .. }
        | Expr::ArraySubquery(_)
        | Expr::InSub { .. }
        | Expr::Exists { .. }
        | Expr::ResolvedCol { .. } => {}
        // v0.87: quantified comparison — the left side is outer-scope
        // (the subquery has its own scope, like InSub).
        Expr::Quantified { left, .. } => collect_col_refs(left, out),
        Expr::UserOp { left, right, .. } => {
            collect_col_refs(left, out);
            collect_col_refs(right, out);
        }
        // v0.79: array expressions — collect from elements/operands.
        Expr::ArrayCtor { elems, .. } => {
            for e in elems {
                collect_col_refs(e, out);
            }
        }
        Expr::Subscript { array, indices } => {
            collect_col_refs(array, out);
            for i in indices {
                collect_col_refs(i, out);
            }
        }
        Expr::Slice { array, bounds } => {
            collect_col_refs(array, out);
            for (l, u) in bounds {
                if let Some(l) = l {
                    collect_col_refs(l, out);
                }
                if let Some(u) = u {
                    collect_col_refs(u, out);
                }
            }
        }
        // v0.10: window functions — collect from args, PARTITION BY and
        // ORDER BY.
        Expr::Window {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for a in args {
                collect_col_refs(a, out);
            }
            for p in partition_by {
                collect_col_refs(p, out);
            }
            for o in order_by {
                collect_col_refs(&o.expr, out);
            }
        }
    }
}

/// v1.96: collect every named (user) type targeted by a cast in
/// the expression — the set PG19 checks USAGE on at parse time
/// (aclchk type checks in parse analysis).
pub(crate) fn collect_cast_type_names(e: &Expr, out: &mut Vec<String>) {
    match e {
        // v0.95: named args are transparent to inspection.
        Expr::NamedArg { expr, .. } => collect_cast_type_names(expr, out),
        Expr::CurrentOf(_) => {}
        Expr::Column { .. } => {}
        // v0.73: a whole-row ref depends on every column of the range.
        Expr::WholeRow { .. } => {}
        Expr::Arith { left, right, .. } => {
            collect_cast_type_names(left, out);
            collect_cast_type_names(right, out);
        }
        Expr::Cast { expr, .. } => collect_cast_type_names(expr, out),
        // v0.81: composite expressions — recurse into sub-expressions.
        Expr::CastNamed { expr, name } => {
            out.push(name.clone());
            collect_cast_type_names(expr, out)
        }
        // v2.21: COLLATE / COLLATION FOR are transparent wrappers.
        Expr::Collate { expr, .. } | Expr::CollationFor { expr } => {
            collect_cast_type_names(expr, out)
        }
        // v1.86: AT TIME ZONE depends on both operands.
        Expr::AtTimeZone { expr, zone } => {
            collect_cast_type_names(expr, out);
            if let Some(z) = zone {
                collect_cast_type_names(z, out);
            }
        }
        Expr::Row(elems) => {
            for e in elems {
                collect_cast_type_names(e, out);
            }
        }
        Expr::FieldAccess { expr, .. } => collect_cast_type_names(expr, out),
        Expr::Concat(a, b) | Expr::And(a, b) | Expr::Or(a, b) => {
            collect_cast_type_names(a, out);
            collect_cast_type_names(b, out);
        }
        Expr::JsonOp { left, right, .. } => {
            collect_cast_type_names(left, out);
            collect_cast_type_names(right, out);
        }
        Expr::Not(a) => collect_cast_type_names(a, out),
        Expr::BitNot(a) => collect_cast_type_names(a, out),
        Expr::Neg(a) => collect_cast_type_names(a, out),
        // v0.55: CASE — collect from every arm.
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                collect_cast_type_names(o, out);
            }
            for (k, r) in whens {
                collect_cast_type_names(k, out);
                collect_cast_type_names(r, out);
            }
            if let Some(e) = else_ {
                collect_cast_type_names(e, out);
            }
        }
        Expr::Like { expr, pattern, .. } => {
            collect_cast_type_names(expr, out);
            collect_cast_type_names(pattern, out);
        }
        // v0.68: regex match visits both operands like LIKE.
        Expr::Regex { expr, pattern, .. } => {
            collect_cast_type_names(expr, out);
            collect_cast_type_names(pattern, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_cast_type_names(expr, out);
            collect_cast_type_names(low, out);
            collect_cast_type_names(high, out);
        }
        Expr::IsBool { expr, .. } | Expr::IsNull { expr, .. } => collect_cast_type_names(expr, out),
        Expr::IsDistinctFrom { left, right, .. } => {
            collect_cast_type_names(left, out);
            collect_cast_type_names(right, out);
        }
        Expr::Extract { from, .. } => collect_cast_type_names(from, out),
        Expr::Cmp { left, right, .. } => {
            collect_cast_type_names(left, out);
            collect_cast_type_names(right, out);
        }
        Expr::Func { args, .. } => {
            for a in args {
                collect_cast_type_names(a, out);
            }
        }
        Expr::Literal(_)
        | Expr::Param(_)
        | Expr::Agg { .. }
        | Expr::WithinGroup { .. }
        | Expr::ScalarSub(_)
        | Expr::JsonArraySubq { .. }
        | Expr::ArraySubquery(_)
        | Expr::InSub { .. }
        | Expr::Exists { .. }
        | Expr::ResolvedCol { .. } => {}
        // v0.87: quantified comparison — the left side is outer-scope
        // (the subquery has its own scope, like InSub).
        Expr::Quantified { left, .. } => collect_cast_type_names(left, out),
        Expr::UserOp { left, right, .. } => {
            collect_cast_type_names(left, out);
            collect_cast_type_names(right, out);
        }
        // v0.79: array expressions — collect from elements/operands.
        Expr::ArrayCtor { elems, .. } => {
            for e in elems {
                collect_cast_type_names(e, out);
            }
        }
        Expr::Subscript { array, indices } => {
            collect_cast_type_names(array, out);
            for i in indices {
                collect_cast_type_names(i, out);
            }
        }
        Expr::Slice { array, bounds } => {
            collect_cast_type_names(array, out);
            for (l, u) in bounds {
                if let Some(l) = l {
                    collect_cast_type_names(l, out);
                }
                if let Some(u) = u {
                    collect_cast_type_names(u, out);
                }
            }
        }
        // v0.10: window functions — collect from args, PARTITION BY and
        // ORDER BY.
        Expr::Window {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for a in args {
                collect_cast_type_names(a, out);
            }
            for p in partition_by {
                collect_cast_type_names(p, out);
            }
            for o in order_by {
                collect_cast_type_names(&o.expr, out);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// v0.11: privileges and grant targets
// ---------------------------------------------------------------------------

/// v0.11: a GRANT/REVOKE privilege, optionally restricted to a column
/// list (`GRANT SELECT (a, b) ON t TO r`). An empty `columns` means the
/// privilege applies to the whole object.
#[derive(Clone, Debug, PartialEq)]
pub struct PrivSpec {
    pub priv_: Privilege,
    pub columns: Vec<String>,
}

/// A single privilege name from GRANT / REVOKE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privilege {
    Select,
    Insert,
    Update,
    Delete,
    Truncate,
    References,
    Trigger,
    All,
    /// USAGE (sequences).
    Usage,
    /// CONNECT (database).
    Connect,
    /// v1.96: EXECUTE (functions) — rides the PRIV_USAGE bit in ACLs.
    Execute,
    /// v1.96: CREATE (schemas/databases) — rides PRIV_REFERENCES bit
    /// position in schema contexts only; never stored on tables.
    Create,
    /// v1.96: TEMPORARY (databases).
    Temporary,
    /// v1.96: SET / ALTER SYSTEM (parameters) and MAINTAIN (tables).
    Set,
    AlterSystem,
    Maintain,
}

impl Privilege {
    /// Bitmask for table/sequence ACLs. CONNECT has no per-object bit.
    pub fn bits(self) -> u32 {
        match self {
            Privilege::Select => crate::storage::PRIV_SELECT,
            Privilege::Insert => crate::storage::PRIV_INSERT,
            Privilege::Update => crate::storage::PRIV_UPDATE,
            Privilege::Delete => crate::storage::PRIV_DELETE,
            Privilege::Truncate => crate::storage::PRIV_TRUNCATE,
            Privilege::References => crate::storage::PRIV_REFERENCES,
            Privilege::Trigger => crate::storage::PRIV_TRIGGER,
            Privilege::All => crate::storage::PRIV_ALL_TABLE,
            Privilege::Usage => crate::storage::PRIV_USAGE,
            Privilege::Connect => crate::storage::PRIV_CONNECT,
            Privilege::Execute => crate::storage::PRIV_USAGE,
            Privilege::Create => crate::storage::PRIV_REFERENCES,
            Privilege::Temporary => crate::storage::PRIV_TRUNCATE,
            Privilege::Set => crate::storage::PRIV_USAGE,
            Privilege::AlterSystem => crate::storage::PRIV_UPDATE,
            Privilege::Maintain => 512,
        }
    }
}

/// v1.96: a GRANTED BY specification.
#[derive(Clone, Debug, PartialEq)]
pub enum Grantor {
    Role(String),
    CurrentUser,
    CurrentRole,
    SessionUser,
}

/// What a GRANT / REVOKE applies to.
#[derive(Clone, Debug)]
pub enum GrantObject {
    Table(Vec<String>),
    Sequence(String),
    Database,
    /// v1.96: GRANT/REVOKE ON FUNCTION name(args), ... — base names.
    Function(Vec<String>),
    /// v1.96: GRANT/REVOKE ON LANGUAGE name.
    Language(String),
    /// v1.96: GRANT/REVOKE ON SCHEMA name (accepted; the engine is
    /// single-namespace so only existence is validated).
    Schema(Vec<String>),
    /// v1.96: GRANT/REVOKE ON TYPE name — the base name.
    Type(String),
    /// v1.96: GRANT/REVOKE ON DOMAIN name — shares the type ACL
    /// store; exec validates the name is actually a domain.
    Domain(String),
    /// v1.96: GRANT/REVOKE ON ALL TABLES/SEQUENCES IN SCHEMA (expanded
    /// at exec to the live object list).
    AllTables,
    AllSequences,
    /// v1.96: GRANT/REVOKE ON ALL FUNCTIONS / PROCEDURES / ROUTINES
    /// IN SCHEMA name (expanded at exec; routines = both kinds).
    AllFunctionsInSchema(String),
    AllProceduresInSchema(String),
    AllRoutinesInSchema(String),
    /// v1.96: GRANT/REVOKE ON LARGE OBJECT oid [, ...].
    LargeObject(Vec<i64>),
    /// v1.96: GRANT/REVOKE ON PROCEDURE name(args), ... — base names.
    Procedure(Vec<String>),
    /// v2.36: GRANT/REVOKE USAGE ON FOREIGN DATA WRAPPER name [, ...].
    ForeignDataWrapper(Vec<String>),
    /// v2.36: GRANT/REVOKE USAGE ON FOREIGN SERVER name [, ...].
    ForeignServer(Vec<String>),
}

/// v0.16: FETCH / MOVE direction. Counts are row counts; `None` means ALL.
#[derive(Clone, Debug)]
pub enum FetchDir {
    /// `NEXT`, bare `FETCH`, or `FORWARD [n]`.
    Forward(Option<i64>),
    /// `PRIOR` or `BACKWARD [n]`.
    Backward(Option<i64>),
    Absolute(i64),
    Relative(i64),
    First,
    Last,
}

/// v2.12: a `CREATE FUNCTION` argument mode (PG19 `FunctionParameterMode`).
/// The stored byte form lives on `FuncDef::arg_modes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgMode {
    In,
    Out,
    Inout,
    Variadic,
}

impl ArgMode {
    /// Byte code stored in `FuncDef::arg_modes` (and the WAL /
    /// checkpoint images).
    pub fn code(self) -> u8 {
        match self {
            ArgMode::In => 0,
            ArgMode::Out => 1,
            ArgMode::Inout => 2,
            ArgMode::Variadic => 3,
        }
    }
    pub fn from_code(b: u8) -> ArgMode {
        match b {
            1 => ArgMode::Out,
            2 => ArgMode::Inout,
            3 => ArgMode::Variadic,
            _ => ArgMode::In,
        }
    }
    /// Input arguments (IN / INOUT / VARIADIC) form the function's
    /// identity and are supplied by the caller (PG19 proargtypes
    /// covers exactly these).
    pub fn is_input(self) -> bool {
        !matches!(self, ArgMode::Out)
    }
    /// Output arguments (OUT / INOUT) form the function's result row.
    pub fn is_output(self) -> bool {
        matches!(self, ArgMode::Out | ArgMode::Inout)
    }
}

/// v0.86: a single `CREATE FUNCTION` argument: the optional argument
/// name and the declared type name as written.
#[derive(Clone, Debug)]
pub struct FuncArg {
    pub name: Option<String>,
    pub type_name: String,
    /// v1.96: the arg DEFAULT expression, when written. Carried so
    /// CREATE FUNCTION can run the PG19 type-USAGE walk over the
    /// casts it names (defaults are not yet evaluated at call time).
    pub default: Option<Expr>,
    /// v2.12: the argument mode (IN when no mode keyword was written).
    pub mode: ArgMode,
}

/// v0.86: function languages we can execute. `plpgsql` is accepted only
/// for the bounded single-`RETURN` subset (v0.97): a body of the form
/// `BEGIN RETURN <expr>; END` is desugared to `SELECT <expr>` at CREATE
/// time (see `desugar_plpgsql_body`); anything else in plpgsql is an
/// honest 0A000. v1.32: unknown language names are no longer rejected by
/// the parser — the executor resolves them and raises 42883
/// (`language "%s" does not exist`, like PG19's proclang.c
/// `get_language_oid`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuncLang {
    Sql,
    Internal,
    /// v0.97: bounded plpgsql (single RETURN statement bodies only).
    Plpgsql,
}

/// v0.97: one `ALTER DOMAIN` action (PG19 AlterDomainStmt, bounded to
/// the domain-constraint forms; OWNER/RENAME/SET SCHEMA stay
/// unsupported). `AddConstraint.name` is `None` when the statement
/// omitted `CONSTRAINT name` — the executor auto-names it
/// `<domain>_check[N]` like CREATE DOMAIN does.
#[derive(Clone, Debug)]
pub enum AlterDomainAction {
    AddConstraint {
        name: Option<String>,
        expr: Expr,
        /// v1.97: `... CHECK (expr) NOT VALID` — skips the PG19
        /// existing-data validation (validateDomainCheckConstraint).
        not_valid: bool,
    },
    DropConstraint {
        name: String,
        if_exists: bool,
    },
    SetNotNull,
    DropNotNull,
    SetDefault(DefaultExpr),
    DropDefault,
    /// v1.97: `ALTER DOMAIN name VALIDATE CONSTRAINT cname` — runs
    /// the existing-data validation for a NOT VALID constraint.
    ValidateConstraint {
        name: String,
    },
    /// v2.54: `ALTER DOMAIN name SET SCHEMA new_schema` (PG19
    /// AlterObjectSchemaStmt).
    SetSchema {
        schema: String,
    },
}

/// v1.97: one `ALTER TYPE` attribute action (PG19 AT_AddColumn /
/// AT_AlterColumnType / AT_DropColumn / RenameAttributeStmt on a
/// composite type). `cascade` is the CASCADE behavior; false is
/// RESTRICT (the default).
#[derive(Clone, Debug)]
pub enum AlterTypeAction {
    AddAttribute {
        attr: String,
        col_type: ColType,
        named_type: Option<String>,
        cascade: bool,
    },
    AlterAttribute {
        attr: String,
        col_type: ColType,
        named_type: Option<String>,
        cascade: bool,
    },
    DropAttribute {
        attr: String,
        if_exists: bool,
        cascade: bool,
    },
    RenameAttribute {
        old: String,
        new: String,
        cascade: bool,
    },
    /// v2.50: `ALTER TYPE name ADD VALUE [IF NOT EXISTS] 'label'
    /// [BEFORE 'x' | AFTER 'x']` (PG19 AddEnumValue).
    AddValue {
        label: String,
        if_not_exists: bool,
        /// `Some((before, neighbor_label))`; None appends at the end.
        position: Option<(bool, String)>,
    },
    /// v2.50: `ALTER TYPE name RENAME VALUE 'old' TO 'new'`
    /// (PG19 RenameEnumLabel).
    RenameValue { old: String, new: String },
    /// v2.50: `ALTER TYPE name RENAME TO newname`.
    RenameTo { new_name: String },
    /// v2.54: `ALTER TYPE name SET SCHEMA new_schema` (PG19
    /// AlterObjectSchemaStmt).
    SetSchema { schema: String },
}

/// v0.97: desugar a bounded-plpgsql function body to a SQL SELECT body.
///
/// Accepts (case-insensitively, whitespace-tolerant) exactly:
/// `BEGIN RETURN <expr>; END` — a single RETURN statement. `<expr>` must
/// not contain a semicolon. Returns `SELECT <expr>` preserving the
/// expression's original text, or an error describing why the body is
/// outside the supported subset (the caller maps this to 0A000). This
/// is deliberately not a plpgsql parser: real plpgsql (variables,
/// control flow, multi-statement bodies, EXCEPTION blocks, ...) stays
/// unsupported.
pub fn desugar_plpgsql_body(body: &str) -> Result<String, String> {
    let unsupported = || {
        format!(
            "only single-RETURN plpgsql bodies (BEGIN RETURN expr; END) are supported, got: {}",
            body.chars().take(60).collect::<String>()
        )
    };
    /// Strip an ASCII keyword (case-insensitive) from the front of `s`,
    /// requiring a word boundary after it. Returns the remainder.
    fn strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
        let rest = s.get(..kw.len())?;
        if !rest.eq_ignore_ascii_case(kw) {
            return None;
        }
        let after = s.get(kw.len()..)?;
        // Word boundary: next char must not be ident-continue. The
        // keyword itself may be followed by end-of-string.
        if let Some(c) = after.chars().next() {
            if c.is_alphanumeric() || c == '_' {
                return None;
            }
        }
        Some(after)
    }
    let t = body.trim();
    let t = match t.strip_suffix(';') {
        Some(s) => s.trim_end(),
        None => t,
    };
    let inner = strip_kw(t, "begin").ok_or_else(unsupported)?;
    // The body must end with the END keyword (word boundary before it).
    // Find it by scanning from the end: strip trailing whitespace, then
    // require the last 3 chars to be "end" with a boundary before.
    let inner = inner.trim_end();
    if inner.len() < 3 || !inner[inner.len() - 3..].eq_ignore_ascii_case("end") {
        return Err(unsupported());
    }
    let before_end = &inner[..inner.len() - 3];
    if let Some(c) = before_end.chars().last() {
        if c.is_alphanumeric() || c == '_' {
            return Err(unsupported());
        }
    }
    let stmts = before_end.trim();
    let expr = strip_kw(stmts, "return").ok_or_else(unsupported)?.trim();
    let expr = match expr.strip_suffix(';') {
        Some(s) => s.trim_end(),
        None => expr,
    };
    if expr.is_empty() || expr.contains(';') {
        return Err(unsupported());
    }
    Ok(format!("SELECT {}", expr))
}

// ---------------------------------------------------------------------------
// v1.01: bounded PL/pgSQL statement sequences + EXCEPTION blocks.
//
// PG19 grounding:
// - Grammar: `pl_block` / `exception_sect` / `proc_exceptions` /
//   `proc_conditions` (`src/pl/plpgsql/src/pl_gram.y`).
// - Condition name -> SQLSTATE: `plpgsql_parse_err_condition`
//   (`pl_comp.c`) over `exception_label_map` (generated `plerrcodes.h`).
// - Trap semantics: `exec_stmt_block` / `exception_matches_conditions`
//   (`pl_exec.c`): the first WHEN clause whose condition list matches
//   wins; exact SQLSTATE match, category match for `...000` conditions,
//   OTHERS matches everything except query_canceled (57014) and
//   assert_failure (P0004); the trapped error aborts the block's
//   subtransaction; errors raised inside a handler propagate untrapped.
// - Missing trailing RETURN: `add_dummy_return` (`pl_comp.c`) appends an
//   implicit `RETURN NULL` outside the exception block.
//
// Deliberate deviations from PG19:
// - No subtransactions: a trapped error does NOT roll back the effects
//   of statements that ran before it in the body (rustgres has no
//   subtransaction machinery; ANALYZE — the only supported utility
//   statement — has no transactional effects to roll back anyway).
// - No variables: no DECLARE section, no assignments, and no
//   SQLSTATE/SQLERRM magic variables inside handlers.
// - Statement subset: each statement is `RETURN <expr>` or a supported
//   utility statement (currently only ANALYZE). Anything else is an
//   honest 0A000 at CREATE; a malformed RETURN expression is 42601; an
//   unknown condition name is 42704 (`unrecognized exception condition`,
//   like PG's ERRCODE_UNDEFINED_OBJECT).
// ---------------------------------------------------------------------------

/// v1.01: one statement of a bounded PL/pgSQL body.
#[derive(Clone, Debug)]
pub enum PlpgsqlStmt {
    /// `RETURN <expr>`: stored as the parsed `SELECT <expr>` so the
    /// executor reuses `subst_params` + `run_select` verbatim. Always
    /// `Stmt::Select` (enforced at parse).
    Return(Stmt),
    /// A supported utility statement, parsed at CREATE (currently only
    /// `Stmt::Analyze`); executed for side effects, results discarded.
    Utility(Stmt),
    /// v1.02: `RAISE NOTICE|EXCEPTION '<format>' [, <expr> ...]`.
    /// Reuses the v1.00 trigger-body [`RaiseLevel`] enum and the shared
    /// `%-format` evaluator (`format_raise_message` in exec.rs) — the
    /// parse shape mirrors the trigger-body RAISE. Unsupported levels
    /// (DEBUG/LOG/INFO/WARNING) are rejected at parse with 0A000, like
    /// trigger bodies.
    Raise {
        level: RaiseLevel,
        format: String,
        args: Vec<Expr>,
        /// v2.11: explicit SQLSTATE (RAISE SQLSTATE / condition-name
        /// RAISE / USING errcode). `None` keeps the default: P0001
        /// for EXCEPTION.
        sqlstate: Option<RaiseCode>,
        /// v2.11: `USING message = <expr>` override, stored as a
        /// parsed `SELECT <expr>`.
        using_message: Option<Box<Stmt>>,
        /// v2.45: PG19 `exec_stmt_raise` rejects a RAISE option that
        /// was already specified (by the format string, a condition
        /// name, or an earlier USING item) with 42601 "RAISE option
        /// already specified: <NAME>" — at RUN time, so the conflict
        /// is recorded here and raised by the executor.
        conflict: Option<String>,
    },
    /// v1.03: `var := <expr>` — scalar assignment to a DECLAREd variable.
    /// Stored as the parsed `SELECT <expr>` (always `Stmt::Select`,
    /// enforced at parse) plus the variable name; the executor evaluates
    /// it like a RETURN and writes the value into the variable's slot.
    Assign { var: String, select: Stmt },
    /// v1.03: `FOR var IN <query> LOOP <stmts> END LOOP` — the loop
    /// variable must be DECLAREd. The query is a row-producing `SELECT`
    /// or `EXPLAIN` (always parsed, enforced at parse); each row binds
    /// the variable to the row's first column, coerced to its declared
    /// type. Only `Assign` and `ReturnNext` are allowed in the body.
    ForQuery {
        var: String,
        query: Stmt,
        body: Vec<PlpgsqlStmt>,
        /// v2.11: the source is `EXECUTE <expr>` (a dynamic query);
        /// `query` then holds the `SELECT <expr>` yielding the
        /// command string instead of the query itself.
        dynamic: bool,
        /// v2.45: `FOR ... IN EXECUTE <expr> USING <expr>, ...` —
        /// USING values bind `$1..` in the dynamic command (PG19
        /// pl_gram.y FOR loop over EXECUTE). Empty for plain queries.
        using: Vec<Stmt>,
    },
    /// v1.03: `RETURN NEXT <expr>` — only valid in `RETURNS SETOF`
    /// functions (enforced at parse). Stored as the parsed
    /// `SELECT <expr>` (always `Stmt::Select`); the executor appends the
    /// row to the result set and continues.
    ReturnNext(Stmt),
    /// v1.96: `PERFORM <expr>` — evaluate the expression (function
    /// calls run for their side effects) and discard the result.
    /// Stored as the parsed `SELECT <expr>`.
    Perform(Stmt),
    /// v1.96: `ASSERT <cond> [, <message>]` — raise P0004 when the
    /// condition is not true. Both parts stored as parsed
    /// `SELECT <expr>` statements.
    Assert { cond: Stmt, message: Option<Stmt> },
    /// v2.11: `IF <cond> THEN ... [ELSIF <cond> THEN ...] [ELSE ...]
    /// END IF` (PG19 PLPGSQL_STMT_IF). Conditions are stored as
    /// `SELECT <cond>` statements — the `IF count(*) = 0 FROM t`
    /// splice form is then just a SELECT whose item is the
    /// condition, exactly like PG's exec_eval_expr path.
    If {
        branches: Vec<(Stmt, Vec<PlpgsqlStmt>)>,
        else_body: Vec<PlpgsqlStmt>,
    },
    /// v2.11: `SELECT ... INTO <targets>` (PG19 PLPGSQL_STMT_EXECSQL
    /// with an INTO clause). Non-STRICT: no rows leaves targets NULL
    /// and FOUND false; extra rows are ignored after the first.
    /// STRICT: no rows is P0002, more than one row is P0003.
    SelectInto {
        targets: Vec<PlTarget>,
        query: Box<Stmt>,
        strict: bool,
    },
    /// v2.11: a bare DML statement (`INSERT` / `UPDATE` / `DELETE` /
    /// `MERGE`, including WITH forms) executed through the statement
    /// executor with variable binding (PG19 PLPGSQL_STMT_EXECSQL).
    /// `targets` is the optional `RETURNING ... INTO` clause. Sets
    /// FOUND / ROW_COUNT from the affected row count.
    Dml {
        stmt: Box<Stmt>,
        targets: Option<Vec<PlTarget>>,
        strict: bool,
    },
    /// v2.11: `EXECUTE <expr> [INTO <targets>] [USING <expr>, ...]`
    /// (PG19 PLPGSQL_STMT_DYNEXECUTE). The expression is stored as a
    /// parsed `SELECT <expr>` yielding the command string; USING
    /// expressions are stored the same way and bind `$1..` in the
    /// dynamic command.
    ExecuteInto {
        expr: Box<Stmt>,
        targets: Option<Vec<PlTarget>>,
        strict: bool,
        using: Vec<Stmt>,
    },
    /// v2.11: `PERFORM <query>` — a full SELECT (or WITH...SELECT)
    /// run for effect, rows discarded, FOUND set (PG19
    /// PLPGSQL_STMT_PERFORM over an EXECSQL query).
    PerformQuery(Box<Stmt>),
    /// v2.11: a nested `BEGIN [DECLARE ...] <stmts> [EXCEPTION ...]
    /// END` block (PG19 PLPGSQL_STMT_BLOCK). Block-local
    /// declarations live in the body's flat `decls` list; `decl_idx`
    /// holds their indices there (name shadowing is resolved by the
    /// CREATE-time rewriter and the executor's scope stack).
    Block {
        label: Option<String>,
        decl_idx: Vec<usize>,
        stmts: Vec<PlpgsqlStmt>,
        handlers: Vec<PlpgsqlHandler>,
    },
    /// v2.11: `FOR var IN [REVERSE] <low> .. <high> [BY <step>] LOOP`
    /// (PG19 PLPGSQL_STMT_FORC). Bounds are `SELECT <expr>`
    /// statements, evaluated once.
    ForRange {
        var: String,
        low: Box<Stmt>,
        high: Box<Stmt>,
        step: Option<Box<Stmt>>,
        reverse: bool,
        body: Vec<PlpgsqlStmt>,
    },
    /// v2.11: `WHILE <cond> LOOP ... END LOOP` (PG19
    /// PLPGSQL_STMT_WHILE). The condition is a `SELECT <cond>`.
    While {
        cond: Box<Stmt>,
        body: Vec<PlpgsqlStmt>,
    },
    /// v2.11: `LOOP ... END LOOP` (PG19 PLPGSQL_STMT_LOOP).
    Loop { body: Vec<PlpgsqlStmt> },
    /// v2.11: `CASE [operand] WHEN ... THEN ... [ELSE ...] END CASE`
    /// (PG19 PLPGSQL_STMT_CASE). Branches are stored uniformly as
    /// `SELECT <bool>` condition statements (a simple CASE folds the
    /// operand comparison into the condition text at parse time).
    Case {
        branches: Vec<(Stmt, Vec<PlpgsqlStmt>)>,
        else_body: Vec<PlpgsqlStmt>,
    },
    /// v2.11: `EXIT [label] [WHEN <cond>]` (PG19 PLPGSQL_STMT_EXIT).
    /// Labels are parsed and ignored (loops are not labeled in the
    /// bounded executor; EXIT always leaves the innermost loop).
    Exit { when: Option<Box<Stmt>> },
    /// v2.11: `CONTINUE [label] [WHEN <cond>]`.
    Continue { when: Option<Box<Stmt>> },
    /// v2.11: `RETURN QUERY <select>` (PG19
    /// PLPGSQL_STMT_RETURN_QUERY): append every result row to the
    /// SETOF result and continue.
    ReturnQuery(Box<Stmt>),
    /// v2.11: `RETURN QUERY EXECUTE <expr>`: like RETURN QUERY over
    /// a dynamically built command string.
    /// v2.12: `USING <expr>, ...` values bind `$1..` in the command.
    ReturnQueryExecute { expr: Box<Stmt>, using: Vec<Stmt> },
    /// v2.12: bare `RETURN NEXT` (PG19 PLPGSQL_STMT_RETURN_NEXT with
    /// no expression): appends the current OUT / RETURNS TABLE
    /// output row to the SETOF result.
    ReturnNextBare,
    /// v2.12: `OPEN <cursor>` for a bound cursor declaration, with
    /// the OPEN argument list (empty when the cursor takes no
    /// parameters). Arguments are (optional parameter name, value
    /// expression as a `SELECT <expr>` statement) in written order.
    OpenBound {
        var: String,
        args: Vec<(Option<String>, Stmt)>,
    },
    /// v2.12: `OPEN <var> [SCROLL] FOR <query>` and
    /// `OPEN <var> [SCROLL] FOR EXECUTE <expr> [USING ...]`
    /// (PG19 PLPGSQL_STMT_OPEN). `scroll` is the effective
    /// scrollability (declaration default applied at parse).
    OpenFor {
        var: String,
        scroll: bool,
        query: Option<Box<Stmt>>,
        dynamic: Option<Box<Stmt>>,
        using: Vec<Stmt>,
    },
    /// v2.12: `FETCH [direction] [FROM|IN] <var> [INTO <targets>]`
    /// (PG19 PLPGSQL_STMT_FETCH). The count expression (for
    /// FORWARD/BACKWARD/RELATIVE/ABSOLUTE n) is a `SELECT <expr>`.
    Fetch {
        var: String,
        dir: PlFetchDir,
        count: Option<Box<Stmt>>,
        targets: Option<Vec<PlTarget>>,
    },
    /// v2.12: `MOVE [direction] [FROM|IN] <var>` — a FETCH with no
    /// INTO target (PG19 PLPGSQL_STMT_FETCH with is_move).
    Move {
        var: String,
        dir: PlFetchDir,
        count: Option<Box<Stmt>>,
    },
    /// v2.12: `CLOSE <var>` (PG19 PLPGSQL_STMT_CLOSE).
    Close { var: String },
    /// v2.45: `FOREACH <var>[, ...] [SLICE <n>] IN ARRAY <expr> LOOP
    /// ... END LOOP` (PG19 PLPGSQL_STMT_FOREACH_A). The array
    /// expression is stored as a parsed `SELECT <expr>`. With
    /// several vars they form a row target: each iterated element
    /// must be a record whose fields fill the vars in order.
    Foreach {
        vars: Vec<String>,
        slice: i64,
        array: Box<Stmt>,
        body: Vec<PlpgsqlStmt>,
    },
    /// v2.12: `FOR <var> IN <cursor>[(args)] LOOP ... END LOOP`
    /// (PG19 PLPGSQL_STMT_FORC over a cursor): opens the cursor,
    /// binds each fetched row to the record variable, and closes
    /// the cursor when the loop ends.
    ForCursor {
        var: String,
        cursor: String,
        args: Vec<(Option<String>, Stmt)>,
        body: Vec<PlpgsqlStmt>,
    },
    /// v2.11: bare `RETURN` (PG19 PLPGSQL_STMT_RETURN with a NULL
    /// expression): ends a void function/procedure; in a SETOF
    /// function it returns the accumulated rows; in a scalar
    /// function it is the fall-off-the-end error (2F005).
    ReturnBare,
    /// v2.11: `rec.field := <expr>` — assignment to one field of a
    /// record variable. Stored like `Assign` (a `SELECT <expr>`).
    AssignField {
        var: String,
        field: String,
        select: Stmt,
    },
    /// v2.11: `$n := <expr>` — assignment to a positional parameter
    /// (an OUT/INOUT argument in PG).
    AssignParam { index: u32, select: Stmt },
    /// v2.45: `var[sub][...] := <expr>` and `rec.field[sub] := <expr>`
    /// — subscript assignment into an array variable or an array
    /// field of a record variable (PG19 PLPGSQL_STMT_ASSIGN with an
    /// indirection on the target). Indices and the value are stored
    /// as parsed `SELECT <expr>` statements.
    AssignSubscript {
        var: String,
        field: Option<String>,
        indices: Vec<Stmt>,
        select: Stmt,
    },
    /// v2.11: `GET [STACKED] DIAGNOSTICS <target> = <item> [, ...]`
    /// (PG19 PLPGSQL_STMT_GETDIAG). Items are lowercased item names
    /// (`row_count`, `returned_sqlstate`, ...).
    GetDiagnostics {
        stacked: bool,
        assigns: Vec<(PlTarget, String)>,
    },
    /// v2.11: bare `RAISE` — re-raise the error caught by the
    /// enclosing EXCEPTION handler (PG19 PLPGSQL_STMT_RAISE with no
    /// options).
    Reraise,
}

/// v2.12: a plpgsql FETCH/MOVE direction (PG19 `FetchDirection`).
/// Counts ride separately (they are expressions in plpgsql).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlFetchDir {
    Forward,
    Backward,
    ForwardAll,
    BackwardAll,
    Absolute,
    Relative,
    First,
    Last,
}

/// v2.11: how a RAISE's SQLSTATE is determined at run time.
#[derive(Clone, Debug)]
pub enum RaiseCode {
    /// A literal 5-char SQLSTATE (from `RAISE SQLSTATE 'xxxxx'`,
    /// a condition name resolved at parse time, or
    /// `USING errcode = 'xxxxx'` / `errcode = <condition name>`).
    Lit(String),
    /// `USING errcode = <expr>`: a `SELECT <expr>` statement whose
    /// value is the SQLSTATE text (or a condition name).
    Expr(Box<Stmt>),
}

/// v2.11: an assignment / INTO target in a plpgsql body.
#[derive(Clone, Debug, PartialEq)]
pub enum PlTarget {
    /// A DECLAREd variable (or a function argument name).
    Var(String),
    /// `rec.field` — one field of a record variable.
    Field(String, String),
    /// `$n` — a positional parameter.
    Param(u32),
}

/// v1.01: one `WHEN <conditions> THEN <statements>` clause.
#[derive(Clone, Debug)]
pub struct PlpgsqlHandler {
    /// Trapped SQLSTATEs in source order (one condition name may expand
    /// to several codes, like PG's `PLpgSQL_condition` list). The
    /// pseudo-condition OTHERS is stored as the sentinel
    /// `PLPGSQL_OTHERS_SENTINEL`.
    pub sqlstates: Vec<String>,
    pub stmts: Vec<PlpgsqlStmt>,
}

/// v1.01: a parsed bounded PL/pgSQL body:
/// `[DECLARE <decls>] BEGIN <stmts> [EXCEPTION <handlers>] END`.
#[derive(Clone, Debug)]
pub struct PlpgsqlBody {
    /// v1.03: scalar variable declarations from an optional `DECLARE`
    /// section (empty when the body has none).
    /// v2.11: also holds nested-block declarations (flat, in parse
    /// order) and the implicit `found` variable (appended last when
    /// the body declares no variable of that name).
    pub decls: Vec<PlpgsqlDecl>,
    /// v2.11: the body's `<<label>>`, if any (for label-qualified
    /// variable references like `outer.rec.field`).
    pub label: Option<String>,
    /// v2.45: a leading `#variable_conflict <mode>` option line
    /// (PG19 pl_comp.c): "error" | "use_variable" | "use_column".
    /// Overrides the plpgsql.variable_conflict GUC for this body.
    pub variable_conflict: Option<String>,
    /// v2.45: a leading `#print_strict_params on|off` option line
    /// (PG19 pl_comp.c). None = no directive; the executor falls
    /// back to the plpgsql.print_strict_params GUC. When on, STRICT
    /// row-count errors carry the query parameters in DETAIL.
    pub print_strict_params: Option<bool>,
    /// v2.45: set by the CREATE-time rewriter when the effective
    /// variable-conflict mode is "error" and a body query references
    /// a name that is both a variable and a column of one of the
    /// query's tables (PG19 raises 42702 at first execution). The
    /// executor raises it when the body starts running.
    pub conflict_error: Option<String>,
    pub stmts: Vec<PlpgsqlStmt>,
    pub handlers: Vec<PlpgsqlHandler>,
    /// v1.96 finishing pass: the main statement list ends with the
    /// implicit dummy RETURN appended by
    /// `plpgsql_ensure_trailing_return`. The executor treats
    /// reaching it as falling off the end (PG19: 2F005 for non-void
    /// functions), not as a real RETURN NULL.
    pub trailing_dummy: bool,
}

/// v1.03: one scalar variable declaration (`name type`) from a plpgsql
/// `DECLARE` section. No initializers, no row/record types.
/// v2.11: full declaration grammar (PG19 pl_gram.y decl_statement):
/// initializers (`:=` / `=` / DEFAULT), `ALIAS FOR $n|name`, record /
/// %TYPE / %ROWTYPE types, and cursor declarations (parsed as
/// refcursor placeholders; cursor machinery is held back).
#[derive(Clone, Debug)]
pub struct PlpgsqlDecl {
    pub name: String,
    /// The declared type name as written (empty for ALIAS decls
    /// until the CREATE-time fixup copies the aliased arg's type).
    pub type_name: String,
    /// v2.11: initializer expression, stored as `SELECT <expr>`.
    pub default: Option<Stmt>,
    /// v2.11: `ALIAS FOR <target>` — the target text (`$1`, an
    /// argument/variable name, or `new` / `old`).
    pub alias_for: Option<String>,
    /// v2.11: for ALIAS declarations, the 1-based parameter slot the
    /// alias resolves to, computed by the CREATE/rebuild rewrite
    /// (which knows the argument names). `None` until rewritten.
    pub alias_slot: Option<u32>,
    /// v2.11: a `CURSOR ... FOR query` declaration (held back at
    /// run time; the slot behaves as a NULL refcursor).
    /// v2.12: cursor machinery is live; see `cursor_query`.
    pub is_cursor: bool,
    /// v2.11: an implicit declaration invented by the parser (a FOR
    /// loop variable, or the `found` variable). Implicit decls may
    /// share a name with a function argument (the argument wins in
    /// the CREATE-time rewrite map).
    pub implicit: bool,
    /// v2.12: for a bound-cursor declaration, the declared query
    /// (a `Stmt::Select`), with its parameter names rewritten to
    /// extra `$N` slots past the decl vector by the CREATE-time
    /// rewriter. `None` for plain refcursor variables.
    pub cursor_query: Option<Box<Stmt>>,
    /// v2.12: a bound cursor's declared parameters, in order:
    /// (name, type name as written).
    pub cursor_params: Vec<(String, String)>,
    /// v2.12: scrollability of a bound cursor: `Some(true)` for
    /// SCROLL, `Some(false)` for NO SCROLL, `None` when the
    /// declaration did not say (PG defaults to NO SCROLL for
    /// plpgsql cursors unless the query needs it — treated as
    /// non-scroll here).
    pub cursor_scroll: Option<bool>,
    /// v2.12: the declaration used the CONSTANT keyword (an OPEN on
    /// a constant refcursor whose value is already set is PG's
    /// "variable is declared CONSTANT" error at OPEN time; the
    /// constant_refcursor family).
    pub is_constant: bool,
    /// v2.22: the declaration's COLLATE name, if any (PG19
    /// pl_gram.y decl_statement opt_collate). The executor seeds
    /// the variable's tracked collation from it.
    pub collation: Option<String>,
    /// v2.45: the declaration carried NOT NULL (PG19
    /// PLpgSQL_var.notnull): assigning NULL is 22004
    /// (pl_exec.c exec_assign_value).
    pub not_null: bool,
    /// v2.45: the scalar typmod written on the declaration's type
    /// (`numeric(4,2)` -> (4, 2); `numeric(4)` -> (4, 0)), retained
    /// separately because `type_name` carries the bare name for
    /// catalog resolution. PG19 enforces it on assignment —
    /// including the element coercion of a subscript assignment
    /// (bug #5717) — where the bare-name model previously dropped
    /// it entirely.
    pub typmod: Option<(u32, i32)>,
}

/// v1.01: sentinel for the OTHERS pseudo-condition (never a real
/// SQLSTATE; PG keeps it as the `PLPGSQL_OTHERS` enum value in
/// `pl_comp.c`).
pub(crate) const PLPGSQL_OTHERS_SENTINEL: &str = "OTHERS";

pub(crate) static PLPGSQL_CONDITIONS: &[(&str, &str)] = &[
    ("active_sql_transaction", "25001"),
    ("admin_shutdown", "57P01"),
    ("ambiguous_alias", "42P09"),
    ("ambiguous_column", "42702"),
    ("ambiguous_function", "42725"),
    ("ambiguous_parameter", "42P08"),
    ("array_subscript_error", "2202E"),
    ("assert_failure", "P0004"),
    ("bad_copy_file_format", "22P04"),
    ("branch_transaction_already_active", "25002"),
    ("cannot_coerce", "42846"),
    ("cannot_connect_now", "57P03"),
    ("cant_change_runtime_param", "55P02"),
    ("cardinality_violation", "21000"),
    ("case_not_found", "20000"),
    ("character_not_in_repertoire", "22021"),
    ("check_violation", "23514"),
    ("collation_mismatch", "42P21"),
    ("config_file_error", "F0000"),
    ("configuration_limit_exceeded", "53400"),
    ("connection_does_not_exist", "08003"),
    ("connection_exception", "08000"),
    ("connection_failure", "08006"),
    ("containing_sql_not_permitted", "38001"),
    ("crash_shutdown", "57P02"),
    ("data_corrupted", "XX001"),
    ("data_exception", "22000"),
    ("database_dropped", "57P04"),
    ("datatype_mismatch", "42804"),
    ("datetime_field_overflow", "22008"),
    ("deadlock_detected", "40P01"),
    ("dependent_objects_still_exist", "2BP01"),
    ("dependent_privilege_descriptors_still_exist", "2B000"),
    ("diagnostics_exception", "0Z000"),
    ("disk_full", "53100"),
    ("division_by_zero", "22012"),
    ("duplicate_alias", "42712"),
    ("duplicate_column", "42701"),
    ("duplicate_cursor", "42P03"),
    ("duplicate_database", "42P04"),
    ("duplicate_file", "58P02"),
    ("duplicate_function", "42723"),
    ("duplicate_json_object_key_value", "22030"),
    ("duplicate_object", "42710"),
    ("duplicate_prepared_statement", "42P05"),
    ("duplicate_schema", "42P06"),
    ("duplicate_table", "42P07"),
    ("error_in_assignment", "22005"),
    ("escape_character_conflict", "2200B"),
    ("event_trigger_protocol_violated", "39P03"),
    ("exclusion_violation", "23P01"),
    ("external_routine_exception", "38000"),
    ("external_routine_invocation_exception", "39000"),
    ("fdw_column_name_not_found", "HV005"),
    ("fdw_dynamic_parameter_value_needed", "HV002"),
    ("fdw_error", "HV000"),
    ("fdw_function_sequence_error", "HV010"),
    ("fdw_inconsistent_descriptor_information", "HV021"),
    ("fdw_invalid_attribute_value", "HV024"),
    ("fdw_invalid_column_name", "HV007"),
    ("fdw_invalid_column_number", "HV008"),
    ("fdw_invalid_data_type", "HV004"),
    ("fdw_invalid_data_type_descriptors", "HV006"),
    ("fdw_invalid_descriptor_field_identifier", "HV091"),
    ("fdw_invalid_handle", "HV00B"),
    ("fdw_invalid_option_index", "HV00C"),
    ("fdw_invalid_option_name", "HV00D"),
    ("fdw_invalid_string_format", "HV00A"),
    ("fdw_invalid_string_length_or_buffer_length", "HV090"),
    ("fdw_invalid_use_of_null_pointer", "HV009"),
    ("fdw_no_schemas", "HV00P"),
    ("fdw_option_name_not_found", "HV00J"),
    ("fdw_out_of_memory", "HV001"),
    ("fdw_reply_handle", "HV00K"),
    ("fdw_schema_not_found", "HV00Q"),
    ("fdw_table_not_found", "HV00R"),
    ("fdw_too_many_handles", "HV014"),
    ("fdw_unable_to_create_execution", "HV00L"),
    ("fdw_unable_to_create_reply", "HV00M"),
    ("fdw_unable_to_establish_connection", "HV00N"),
    ("feature_not_supported", "0A000"),
    ("file_name_too_long", "58P03"),
    ("floating_point_exception", "22P01"),
    ("foreign_key_violation", "23503"),
    ("function_executed_no_return_statement", "2F005"),
    ("generated_always", "428C9"),
    ("grouping_error", "42803"),
    ("held_cursor_requires_same_isolation_level", "25008"),
    ("idle_in_transaction_session_timeout", "25P03"),
    ("idle_session_timeout", "57P05"),
    ("in_failed_sql_transaction", "25P02"),
    ("inappropriate_access_mode_for_branch_transaction", "25003"),
    (
        "inappropriate_isolation_level_for_branch_transaction",
        "25004",
    ),
    ("indeterminate_collation", "42P22"),
    ("indeterminate_datatype", "42P18"),
    ("index_corrupted", "XX002"),
    ("indicator_overflow", "22022"),
    ("insufficient_privilege", "42501"),
    ("insufficient_resources", "53000"),
    ("integrity_constraint_violation", "23000"),
    ("internal_error", "XX000"),
    ("interval_field_overflow", "22015"),
    ("invalid_argument_for_logarithm", "2201E"),
    ("invalid_argument_for_nth_value_function", "22016"),
    ("invalid_argument_for_ntile_function", "22014"),
    ("invalid_argument_for_power_function", "2201F"),
    ("invalid_argument_for_sql_json_datetime_function", "22031"),
    ("invalid_argument_for_width_bucket_function", "2201G"),
    ("invalid_argument_for_xquery", "10608"),
    ("invalid_authorization_specification", "28000"),
    ("invalid_binary_representation", "22P03"),
    ("invalid_catalog_name", "3D000"),
    ("invalid_character_value_for_cast", "22018"),
    ("invalid_column_definition", "42611"),
    ("invalid_column_reference", "42P10"),
    ("invalid_cursor_definition", "42P11"),
    ("invalid_cursor_name", "34000"),
    ("invalid_cursor_state", "24000"),
    ("invalid_database_definition", "42P12"),
    ("invalid_datetime_format", "22007"),
    ("invalid_escape_character", "22019"),
    ("invalid_escape_octet", "2200D"),
    ("invalid_escape_sequence", "22025"),
    ("invalid_foreign_key", "42830"),
    ("invalid_function_definition", "42P13"),
    ("invalid_grant_operation", "0LP01"),
    ("invalid_grantor", "0L000"),
    ("invalid_indicator_parameter_value", "22010"),
    ("invalid_json_text", "22032"),
    ("invalid_locator_specification", "0F001"),
    ("invalid_name", "42602"),
    ("invalid_object_definition", "42P17"),
    ("invalid_parameter_value", "22023"),
    ("invalid_password", "28P01"),
    ("invalid_preceding_or_following_size", "22013"),
    ("invalid_prepared_statement_definition", "42P14"),
    ("invalid_recursion", "42P19"),
    ("invalid_regular_expression", "2201B"),
    ("invalid_role_specification", "0P000"),
    ("invalid_row_count_in_limit_clause", "2201W"),
    ("invalid_row_count_in_result_offset_clause", "2201X"),
    ("invalid_savepoint_specification", "3B001"),
    ("invalid_schema_definition", "42P15"),
    ("invalid_schema_name", "3F000"),
    ("invalid_sql_json_subscript", "22033"),
    ("invalid_sql_statement_name", "26000"),
    ("invalid_sqlstate_returned", "39001"),
    ("invalid_table_definition", "42P16"),
    ("invalid_tablesample_argument", "2202H"),
    ("invalid_tablesample_repeat", "2202G"),
    ("invalid_text_representation", "22P02"),
    ("invalid_time_zone_displacement_value", "22009"),
    ("invalid_transaction_initiation", "0B000"),
    ("invalid_transaction_state", "25000"),
    ("invalid_transaction_termination", "2D000"),
    ("invalid_use_of_escape_character", "2200C"),
    ("invalid_xml_comment", "2200S"),
    ("invalid_xml_content", "2200N"),
    ("invalid_xml_document", "2200M"),
    ("invalid_xml_processing_instruction", "2200T"),
    ("io_error", "58030"),
    ("locator_exception", "0F000"),
    ("lock_file_exists", "F0001"),
    ("lock_not_available", "55P03"),
    ("modifying_sql_data_not_permitted", "2F002"),
    ("modifying_sql_data_not_permitted", "38002"),
    ("more_than_one_sql_json_item", "22034"),
    ("most_specific_type_mismatch", "2200G"),
    ("name_too_long", "42622"),
    ("no_active_sql_transaction", "25P01"),
    ("no_active_sql_transaction_for_branch_transaction", "25005"),
    ("no_data_found", "P0002"),
    ("no_sql_json_item", "22035"),
    ("non_numeric_sql_json_item", "22036"),
    ("non_unique_keys_in_a_json_object", "22037"),
    ("nonstandard_use_of_escape_character", "22P06"),
    ("not_an_xml_document", "2200L"),
    ("not_null_violation", "23502"),
    ("null_value_no_indicator_parameter", "22002"),
    ("null_value_not_allowed", "22004"),
    ("null_value_not_allowed", "39004"),
    ("numeric_value_out_of_range", "22003"),
    ("object_in_use", "55006"),
    ("object_not_in_prerequisite_state", "55000"),
    ("operator_intervention", "57000"),
    ("out_of_memory", "53200"),
    ("plpgsql_error", "P0000"),
    ("program_limit_exceeded", "54000"),
    ("prohibited_sql_statement_attempted", "2F003"),
    ("prohibited_sql_statement_attempted", "38003"),
    ("protocol_violation", "08P01"),
    ("query_canceled", "57014"),
    ("raise_exception", "P0001"),
    ("read_only_sql_transaction", "25006"),
    ("reading_sql_data_not_permitted", "2F004"),
    ("reading_sql_data_not_permitted", "38004"),
    ("reserved_name", "42939"),
    ("restrict_violation", "23001"),
    ("savepoint_exception", "3B000"),
    ("schema_and_data_statement_mixing_not_supported", "25007"),
    ("sequence_generator_limit_exceeded", "2200H"),
    ("serialization_failure", "40001"),
    ("singleton_sql_json_item_required", "22038"),
    ("sql_json_array_not_found", "22039"),
    ("sql_json_item_cannot_be_cast_to_target_type", "2203G"),
    ("sql_json_member_not_found", "2203A"),
    ("sql_json_number_not_found", "2203B"),
    ("sql_json_object_not_found", "2203C"),
    ("sql_json_scalar_required", "2203F"),
    ("sql_routine_exception", "2F000"),
    ("sql_statement_not_yet_complete", "03000"),
    ("sqlclient_unable_to_establish_sqlconnection", "08001"),
    ("sqlserver_rejected_establishment_of_sqlconnection", "08004"),
    ("srf_protocol_violated", "39P02"),
    (
        "stacked_diagnostics_accessed_without_active_handler",
        "0Z002",
    ),
    ("statement_completion_unknown", "40003"),
    ("statement_too_complex", "54001"),
    ("string_data_length_mismatch", "22026"),
    ("string_data_right_truncation", "22001"),
    ("substring_error", "22011"),
    ("syntax_error", "42601"),
    ("syntax_error_or_access_rule_violation", "42000"),
    ("system_error", "58000"),
    ("too_many_arguments", "54023"),
    ("too_many_columns", "54011"),
    ("too_many_connections", "53300"),
    ("too_many_json_array_elements", "2203D"),
    ("too_many_json_object_members", "2203E"),
    ("too_many_rows", "P0003"),
    ("transaction_integrity_constraint_violation", "40002"),
    ("transaction_resolution_unknown", "08007"),
    ("transaction_rollback", "40000"),
    ("transaction_timeout", "25P04"),
    ("trigger_protocol_violated", "39P01"),
    ("triggered_action_exception", "09000"),
    ("triggered_data_change_violation", "27000"),
    ("trim_error", "22027"),
    ("undefined_column", "42703"),
    ("undefined_file", "58P01"),
    ("undefined_function", "42883"),
    ("undefined_object", "42704"),
    ("undefined_parameter", "42P02"),
    ("undefined_table", "42P01"),
    ("unique_violation", "23505"),
    ("unsafe_new_enum_value_usage", "55P04"),
    ("unterminated_c_string", "22024"),
    ("untranslatable_character", "22P05"),
    ("windowing_error", "42P20"),
    ("with_check_option_violation", "44000"),
    ("wrong_object_type", "42809"),
    ("zero_length_character_string", "2200F"),
];

/// v1.01: resolve one WHEN condition name to its SQLSTATE list (PG19
/// `plpgsql_parse_err_condition`, `pl_comp.c`). Names are folded to
/// lowercase like PG's unquoted identifiers; `others` yields the OTHERS
/// sentinel; one name may map to several codes (duplicate labels in
/// `errcodes.txt`, e.g. `null_value_not_allowed`). Unknown names are
/// 42704, mirroring PG's ERRCODE_UNDEFINED_OBJECT `unrecognized
/// exception condition`.
pub(crate) fn plpgsql_condition_named(name: &str) -> Result<Vec<String>, SqlError> {
    let folded = name.to_ascii_lowercase();
    if folded == "others" {
        return Ok(vec![PLPGSQL_OTHERS_SENTINEL.to_string()]);
    }
    let lo = PLPGSQL_CONDITIONS.partition_point(|e| e.0 < folded.as_str());
    let mut out = Vec::new();
    for (n, code) in &PLPGSQL_CONDITIONS[lo..] {
        if *n != folded.as_str() {
            break;
        }
        out.push((*code).to_string());
    }
    if out.is_empty() {
        return Err(SqlError {
            message: format!("unrecognized exception condition \"{}\"", name),
            code: "42704",
        });
    }
    Ok(out)
}

/// v1.01: does a trapped SQLSTATE match a raised error code? (PG19
/// `exception_matches_conditions`, `pl_exec.c`: exact match; category
/// match when the condition is a `...000` class code, i.e. PG's
/// `ERRCODE_IS_CATEGORY` / `ERRCODE_TO_CATEGORY`; OTHERS matches
/// everything except 57014 query_canceled and P0004 assert_failure.)
pub fn plpgsql_condition_matches(condition: &str, code: &str) -> bool {
    if condition == PLPGSQL_OTHERS_SENTINEL {
        return code != "57014" && code != "P0004";
    }
    if condition == code {
        return true;
    }
    let cb = condition.as_bytes();
    let eb = code.as_bytes();
    cb.len() == 5 && eb.len() == 5 && cb[2..] == *b"000" && cb[..2] == eb[..2]
}

/// Strip an ASCII keyword (case-insensitive) from the front of `s`,
/// requiring a word boundary after it. Returns the remainder.
pub(crate) fn plpgsql_strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.get(..kw.len())?;
    if !rest.eq_ignore_ascii_case(kw) {
        return None;
    }
    let after = s.get(kw.len()..)?;
    // Word boundary: next char must not be ident-continue. The keyword
    // itself may be followed by end-of-string.
    if let Some(c) = after.chars().next() {
        if c.is_alphanumeric() || c == '_' {
            return None;
        }
    }
    Some(after)
}

/// Does `s` start with `kw` (case-insensitive, word boundary)?
pub(crate) fn plpgsql_starts_with_kw(s: &str, kw: &str) -> bool {
    plpgsql_strip_kw(s.trim_start(), kw).is_some()
}

/// Strip a trailing END keyword (word boundary before it) from `s`.
/// Returns the remainder, or None if `s` does not end with END.
pub(crate) fn plpgsql_strip_end(s: &str) -> Option<&str> {
    let t = s.trim_end();
    if t.len() < 3 || !t[t.len() - 3..].eq_ignore_ascii_case("end") {
        return None;
    }
    let before = &t[..t.len() - 3];
    if let Some(c) = before.chars().last() {
        if c.is_alphanumeric() || c == '_' {
            return None;
        }
    }
    Some(before)
}

/// v1.01: split a plpgsql body on top-level `;`, respecting
/// single-quoted strings (`''` escapes), double-quoted identifiers
/// (`""` escapes), `--` / `/* */` comments, and `$tag$...$tag$`
/// dollar-quoted strings. `$1`-style parameters are NOT dollar quotes
/// (the char after `$` must not start a digit-led tag).
pub(crate) fn split_plpgsql_chunks(body: &str) -> Vec<String> {
    /// Length of the dollar-quote opening delimiter at `chars[i]`
    /// (`$$` or `$tag$`), or None if this `$` opens no dollar quote.
    fn dollar_open_len(chars: &[char], i: usize) -> Option<usize> {
        if chars[i] != '$' {
            return None;
        }
        let mut j = i + 1;
        if j < chars.len() && chars[j] == '$' {
            return Some(2);
        }
        let tag_start = j;
        while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
            j += 1;
        }
        if j == tag_start || chars[tag_start].is_ascii_digit() {
            return None;
        }
        if j < chars.len() && chars[j] == '$' {
            Some(j - i + 1)
        } else {
            None
        }
    }
    let chars: Vec<char> = body.chars().collect();
    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' => {
                let q = c;
                cur.push(q);
                i += 1;
                while i < chars.len() {
                    let d = chars[i];
                    cur.push(d);
                    i += 1;
                    if d == q {
                        if i < chars.len() && chars[i] == q {
                            cur.push(q);
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            '-' if i + 1 < chars.len() && chars[i + 1] == '-' => {
                while i < chars.len() && chars[i] != '\n' {
                    cur.push(chars[i]);
                    i += 1;
                }
            }
            '/' if i + 1 < chars.len() && chars[i + 1] == '*' => {
                cur.push('/');
                cur.push('*');
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    cur.push(chars[i]);
                    i += 1;
                }
                if i + 1 < chars.len() {
                    cur.push('*');
                    cur.push('/');
                    i += 2;
                }
            }
            '$' => match dollar_open_len(&chars, i) {
                Some(len) => {
                    // Copy through the matching close delimiter; an
                    // unterminated quote swallows the rest (the
                    // statement parse will fail on it later).
                    let mut j = i + len;
                    let mut end = chars.len();
                    while j + len <= chars.len() {
                        if chars[j..j + len] == chars[i..i + len] {
                            end = j + len;
                            break;
                        }
                        j += 1;
                    }
                    cur.extend(chars[i..end].iter());
                    i = end;
                }
                None => {
                    cur.push(c);
                    i += 1;
                }
            },
            ';' => {
                chunks.push(std::mem::take(&mut cur));
                i += 1;
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
    chunks.push(cur);
    chunks
}

/// v1.01: parse one plpgsql statement — `RETURN <expr>` or a supported
/// utility statement. Anything else is an honest 0A000 (outside the
/// bounded subset); a malformed RETURN expression is 42601.
/// v1.02: split `s` on top-level commas: commas inside quotes
/// (single-quoted with `''` escapes, double-quoted), comments are not
/// produced here (the body chunker strips them), or nested
/// `(...)` / `[...]` do not split. Used for the RAISE argument list.
pub(crate) fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth: usize = 0;
    let mut start: usize = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' | '"' => {
                let q = c;
                while let Some((_, d)) = chars.next() {
                    if d == q {
                        if chars.peek().is_some_and(|(_, e)| *e == q) {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
            }
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// v2.11: parse a single-quoted string literal at the start of `s`
/// (an optional `E` prefix is accepted and stripped; backslash
/// escapes are kept raw, a bounded deviation from PG's E-string
/// processing). Returns (content, rest) or None.
pub(crate) fn plpgsql_parse_string_literal(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    let s = if (s.starts_with('E') || s.starts_with('e')) && s[1..].starts_with('\'') {
        &s[1..]
    } else {
        s
    };
    let lit = s.strip_prefix('\'')?;
    let mut out = String::new();
    let mut chars = lit.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\'' {
            if chars.peek().is_some_and(|(_, d)| *d == '\'') {
                out.push('\'');
                chars.next();
            } else {
                return Some((out, &lit[i + 1..]));
            }
        } else {
            out.push(c);
        }
    }
    None
}

/// v1.02/v2.11: parse a RAISE statement (the RAISE keyword already
/// stripped). PG19 pl_gram.y `stmt_raise`: `[level] ['format'
/// [, args]] [USING option = expr [, ...]]`, a condition name, or
/// `SQLSTATE 'xxxxx'`; a bare RAISE re-raises. Levels NOTICE /
/// WARNING / EXCEPTION plus LOG / INFO / DEBUG (notice-class here).
/// Each argument parses as a scalar expression via the same
/// `SELECT <expr>` trick the RETURN path uses.
pub(crate) fn parse_plpgsql_raise(rest: &str) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let rest = rest.trim().trim_end_matches(';').trim();
    if rest.is_empty() {
        return Ok(PlpgsqlStmt::Reraise);
    }
    // Split off a trailing USING clause (top level).
    let (main, using_text) = match plpgsql_top_level_kw(rest, "using") {
        Some(p) => (rest[..p].trim(), Some(rest[p + 5..].trim())),
        None => (rest, None),
    };
    let mut sqlstate: Option<RaiseCode> = None;
    let mut using_message: Option<Box<Stmt>> = None;
    // v2.45: USING option display names in order, for the
    // run-time "RAISE option already specified" check.
    let mut using_names: Vec<&'static str> = Vec::new();
    if let Some(u) = using_text {
        for part in split_top_level_commas(u) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (name, value) = match plpgsql_find_assign_op(part) {
                Some((pos, oplen)) => (
                    part[..pos].trim().to_ascii_lowercase(),
                    part[pos + oplen..].trim(),
                ),
                None => {
                    return Err(syntax(format!(
                        "bad RAISE USING option: {}",
                        part.chars().take(40).collect::<String>()
                    )));
                }
            };
            match name.as_str() {
                "message" => {
                    using_names.push("MESSAGE");
                    let st =
                        parse_statement(&format!("SELECT {}", value)).map_err(|e| SqlError {
                            message: format!("syntax error in RAISE USING message: {}", e.message),
                            code: "42601",
                        })?;
                    if !matches!(st, Stmt::Select(_)) {
                        return Err(syntax(
                            "RAISE USING message did not parse as an expression".to_string(),
                        ));
                    }
                    using_message = Some(Box::new(st));
                }
                "errcode" => {
                    using_names.push("ERRCODE");
                    // Literal string or condition name resolve now;
                    // anything else evaluates at run time.
                    if let Some((lit, tail)) = plpgsql_parse_string_literal(value) {
                        if tail.trim().is_empty() {
                            sqlstate = Some(RaiseCode::Lit(lit.to_uppercase()));
                            continue;
                        }
                    }
                    if let Ok(codes) = plpgsql_condition_named(value) {
                        if let Some(c) = codes.into_iter().next() {
                            sqlstate = Some(RaiseCode::Lit(c));
                            continue;
                        }
                    }
                    let st =
                        parse_statement(&format!("SELECT {}", value)).map_err(|e| SqlError {
                            message: format!("syntax error in RAISE USING errcode: {}", e.message),
                            code: "42601",
                        })?;
                    if !matches!(st, Stmt::Select(_)) {
                        return Err(syntax(
                            "RAISE USING errcode did not parse as an expression".to_string(),
                        ));
                    }
                    sqlstate = Some(RaiseCode::Expr(Box::new(st)));
                }
                // detail / hint / column / constraint / datatype /
                // table / schema: parsed for validity, not stored
                // (the engine has no error-field model for them).
                _ => {
                    match name.as_str() {
                        "detail" => using_names.push("DETAIL"),
                        "hint" => using_names.push("HINT"),
                        "column" => using_names.push("COLUMN"),
                        "constraint" => using_names.push("CONSTRAINT"),
                        "datatype" => using_names.push("DATATYPE"),
                        "table" => using_names.push("TABLE"),
                        "schema" => using_names.push("SCHEMA"),
                        _ => {}
                    }
                    let _ =
                        parse_statement(&format!("SELECT {}", value)).map_err(|e| SqlError {
                            message: format!("syntax error in RAISE USING {}: {}", name, e.message),
                            code: "42601",
                        })?;
                }
            }
        }
    }
    // v2.45: PG19 exec_stmt_raise option-conflict scan: the format
    // string pre-sets MESSAGE, a condition name (or SQLSTATE)
    // pre-sets ERRCODE; scanning the USING items in order, the
    // first already-set option is the run-time 42601.
    let raise_conflict = |preset_msg: bool, preset_code: bool| -> Option<String> {
        let mut seen = std::collections::HashSet::new();
        if preset_msg {
            seen.insert("MESSAGE");
        }
        if preset_code {
            seen.insert("ERRCODE");
        }
        for n in &using_names {
            if !seen.insert(n) {
                return Some((*n).to_string());
            }
        }
        None
    };
    // Level / condition / SQLSTATE / bare format string.
    let mut level = RaiseLevel::Exception;
    let mut rest2 = main;
    let mut default_msg: Option<String> = None;
    let mut cond_named = false;
    let first_word: String = {
        let mut w = String::new();
        for c in main.chars() {
            if c.is_alphanumeric() || c == '_' {
                w.push(c);
            } else {
                break;
            }
        }
        w.to_ascii_lowercase()
    };
    if !first_word.is_empty() {
        match first_word.as_str() {
            "notice" => {
                level = RaiseLevel::Notice;
                rest2 = main[first_word.len()..].trim_start();
            }
            "warning" => {
                level = RaiseLevel::Warning;
                rest2 = main[first_word.len()..].trim_start();
            }
            "exception" => {
                level = RaiseLevel::Exception;
                rest2 = main[first_word.len()..].trim_start();
            }
            "log" | "info" | "debug" => {
                level = RaiseLevel::Notice;
                rest2 = main[first_word.len()..].trim_start();
            }
            "sqlstate" => {
                let after = main[first_word.len()..].trim_start();
                let (code, tail) = plpgsql_parse_string_literal(after).ok_or_else(|| {
                    syntax("RAISE SQLSTATE requires a string literal".to_string())
                })?;
                if code.len() != 5
                    || !code
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
                {
                    return Err(syntax("invalid SQLSTATE code".to_string()));
                }
                sqlstate = Some(RaiseCode::Lit(code));
                rest2 = tail.trim();
                // Any remaining text is the format position; PG
                // treats `RAISE SQLSTATE 'x' USING ...` only, so a
                // non-empty remainder is handled as a format below.
                let _ = rest2;
                return Ok(PlpgsqlStmt::Raise {
                    level: RaiseLevel::Exception,
                    format: String::new(),
                    args: Vec::new(),
                    sqlstate,
                    using_message,
                    conflict: raise_conflict(false, true),
                });
            }
            _ => {
                if let Ok(codes) = plpgsql_condition_named(&first_word) {
                    // RAISE <condition name>: the level is EXCEPTION
                    // and the code is the condition's SQLSTATE.
                    cond_named = true;
                    if sqlstate.is_none() {
                        if let Some(c) = codes.into_iter().next() {
                            sqlstate = Some(RaiseCode::Lit(c));
                        }
                    }
                    default_msg = Some(first_word.replace('_', " "));
                    rest2 = main[first_word.len()..].trim_start();
                }
                // Otherwise the statement starts with its format
                // string (level defaults to EXCEPTION).
            }
        }
    }
    // Format string + optional `, args`.
    let mut format = String::new();
    let mut format_explicit = false;
    let mut args: Vec<Expr> = Vec::new();
    let r = rest2.trim();
    if !r.is_empty() {
        let (fmt, after_fmt) = plpgsql_parse_string_literal(r)
            .ok_or_else(|| syntax("RAISE requires a format string literal".to_string()))?;
        format = fmt;
        format_explicit = true;
        let after_fmt = after_fmt.trim_start();
        if !after_fmt.is_empty() {
            let list = after_fmt
                .strip_prefix(',')
                .ok_or_else(|| syntax("expected ',' after RAISE format string".to_string()))?;
            for part in split_top_level_commas(list) {
                let part = part.trim();
                if part.is_empty() {
                    return Err(syntax(
                        "empty expression in RAISE argument list".to_string(),
                    ));
                }
                let stmt = parse_statement(&format!("SELECT {}", part)).map_err(|e| SqlError {
                    message: format!("syntax error in RAISE argument: {}", e.message),
                    code: "42601",
                })?;
                let Stmt::Select(sel) = stmt else {
                    return Err(SqlError {
                        message: "internal error: RAISE argument did not parse as SELECT"
                            .to_string(),
                        code: "XX000",
                    });
                };
                let mut items = sel.items.into_iter();
                match (items.next(), items.next()) {
                    (Some(SelectItem::Expr { expr, .. }), None) => args.push(expr),
                    _ => {
                        return Err(syntax(format!(
                            "RAISE argument is not a scalar expression: {}",
                            part.chars().take(40).collect::<String>()
                        )));
                    }
                }
            }
        }
    } else if let Some(m) = default_msg {
        format = m;
    }
    // v2.45: PG19 validates the format's placeholder count against
    // the argument list at compile time (pl_gram.y read_raise_stmt:
    // each unescaped % consumes one argument).
    if !format.is_empty() {
        let mut placeholders = 0usize;
        let mut chars = format.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' {
                if chars.peek() == Some(&'%') {
                    chars.next();
                } else {
                    placeholders += 1;
                }
            }
        }
        if args.len() > placeholders {
            return Err(syntax(
                "too many parameters specified for RAISE".to_string(),
            ));
        }
        if args.len() < placeholders {
            return Err(syntax("too few parameters specified for RAISE".to_string()));
        }
    }
    // v2.45: `RAISE [level] USING <options>` with no format and no
    // MESSAGE option is legal (PG19): the message defaults to the
    // errcode's condition name (spaces for underscores), or
    // "raise_exception" for the default P0001.
    if format.is_empty() && using_text.is_some() && using_message.is_none() {
        format = match &sqlstate {
            Some(RaiseCode::Lit(code)) => PLPGSQL_CONDITIONS
                .iter()
                .find(|(_, c)| *c == code.as_str())
                .map(|(n, _)| n.replace('_', " "))
                .unwrap_or_else(|| "raise_exception".to_string()),
            _ => "raise_exception".to_string(),
        };
    }
    // v1.02 compat: a bare level with no format, no condition, and
    // no USING message stays a 42601 (the engine's recorded bounded
    // behavior for `RAISE NOTICE;`).
    if format.is_empty() && args.is_empty() && sqlstate.is_none() && using_message.is_none() {
        return Err(syntax("RAISE requires a format string literal".to_string()));
    }
    Ok(PlpgsqlStmt::Raise {
        level,
        format,
        args,
        sqlstate,
        using_message,
        conflict: raise_conflict(format_explicit, cond_named),
    })
}

/// Skip a `$tag$...$tag$` (or `$$...$$`) dollar-quoted string starting at
/// `chars[i] == '$'`. Returns the index just past the closing delimiter,
/// or `None` if this `$` opens no dollar quote (`$1`-style parameters
/// are not dollar quotes: the char after `$` must not start a digit-led
/// tag).
pub(crate) fn plpgsql_dollar_skip(chars: &[char], i: usize) -> Option<usize> {
    if chars[i] != '$' {
        return None;
    }
    let mut j = i + 1;
    if j < chars.len() && chars[j] == '$' {
        j += 1;
        while j + 1 < chars.len() && !(chars[j] == '$' && chars[j + 1] == '$') {
            j += 1;
        }
        return Some((j + 2).min(chars.len()));
    }
    let tag_start = j;
    while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
        j += 1;
    }
    if j == tag_start || chars[tag_start].is_ascii_digit() {
        return None;
    }
    if j < chars.len() && chars[j] == '$' {
        let delim: Vec<char> = chars[i..=j].to_vec();
        let dl = delim.len();
        let mut k = j + 1;
        while k + dl <= chars.len() && chars[k..k + dl] != delim[..] {
            k += 1;
        }
        return Some((k + dl).min(chars.len()));
    }
    None
}

/// Byte positions of every occurrence of `tok` in `s`, skipping
/// single/double-quoted strings, `--` / `/* */` comments, and
/// `$tag$...$tag$` dollar quotes. When `word` is true the match also
/// requires identifier word boundaries (for keywords); when false any
/// occurrence counts (for the `:=` operator).
pub(crate) fn plpgsql_find_token(s: &str, tok: &str, word: bool) -> Vec<usize> {
    let chars: Vec<char> = s.chars().collect();
    let byte_off: Vec<usize> = s.char_indices().map(|(b, _)| b).collect();
    let tok_chars: Vec<char> = tok.chars().collect();
    let tl = tok_chars.len();
    let mut pos = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if i + 1 < chars.len() && chars[i + 1] == c {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '-' && i + 1 < chars.len() && chars[i + 1] == '-' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        if c == '$' {
            if let Some(next) = plpgsql_dollar_skip(&chars, i) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        if i + tl <= chars.len()
            && chars[i..i + tl]
                .iter()
                .zip(tok_chars.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            let mut ok = true;
            if word {
                // `tok` is ASCII here, so byte slicing is safe.
                let b = byte_off[i];
                if !s[b..b + tok.len()].eq_ignore_ascii_case(tok) {
                    ok = false;
                } else {
                    let before_ok =
                        i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
                    let after_ok = i + tl == chars.len()
                        || !(chars[i + tl].is_alphanumeric() || chars[i + tl] == '_');
                    ok = before_ok && after_ok;
                }
            }
            if ok {
                pos.push(byte_off[i]);
            }
        }
        i += 1;
    }
    pos
}

/// Byte positions of keyword `kw` (case-insensitive, word boundaries)
/// outside strings/comments/dollar quotes.
pub(crate) fn plpgsql_kw_positions(s: &str, kw: &str) -> Vec<usize> {
    plpgsql_find_token(s, kw, true)
}

/// Byte index of the first `:=` outside strings/comments/dollar quotes.
pub(crate) fn plpgsql_find_assign(s: &str) -> Option<usize> {
    plpgsql_find_token(s, ":=", false).into_iter().next()
}

/// Does `s` end with `END LOOP` (word boundaries, case-insensitive)?
/// A trailing quote always defeats the match, so a string literal
/// ending in the words `end loop` can never falsely close a FOR loop.
pub(crate) fn plpgsql_ends_with_end_loop(s: &str) -> bool {
    let t = s.trim_end();
    if t.len() < 8 || !t[t.len() - 8..].eq_ignore_ascii_case("end loop") {
        return false;
    }
    match t[..t.len() - 8].chars().last() {
        None => true,
        Some(c) => !(c.is_alphanumeric() || c == '_'),
    }
}

/// Strip a trailing `END LOOP` (word boundaries, case-insensitive) from
/// `s`. Returns the remainder, or `None`.
pub(crate) fn plpgsql_strip_end_loop(s: &str) -> Option<&str> {
    if !plpgsql_ends_with_end_loop(s) {
        return None;
    }
    let t = s.trim_end();
    Some(t[..t.len() - 8].trim_end())
}

/// v1.03: parse `RETURN <expr>` (the `RETURN` keyword already stripped).
pub(crate) fn parse_plpgsql_return(rest: &str) -> Result<PlpgsqlStmt, SqlError> {
    let expr = rest.trim();
    if expr.is_empty() {
        return Err(SqlError {
            message: "RETURN requires an expression".to_string(),
            code: "42601",
        });
    }
    let stmt = parse_statement(&format!("SELECT {}", expr)).map_err(|e| SqlError {
        message: format!("syntax error in RETURN expression: {}", e.message),
        code: "42601",
    })?;
    if !matches!(stmt, Stmt::Select(_)) {
        return Err(SqlError {
            message: "internal error: RETURN did not parse as SELECT".to_string(),
            code: "XX000",
        });
    }
    Ok(PlpgsqlStmt::Return(stmt))
}

/// v1.03: parse `RETURN NEXT <expr>` (both keywords already stripped).
pub(crate) fn parse_plpgsql_return_next(rest: &str) -> Result<PlpgsqlStmt, SqlError> {
    let expr = rest.trim();
    if expr.is_empty() {
        return Err(SqlError {
            message: "RETURN NEXT requires an expression".to_string(),
            code: "42601",
        });
    }
    let stmt = parse_statement(&format!("SELECT {}", expr)).map_err(|e| SqlError {
        message: format!("syntax error in RETURN NEXT expression: {}", e.message),
        code: "42601",
    })?;
    if !matches!(stmt, Stmt::Select(_)) {
        return Err(SqlError {
            message: "internal error: RETURN NEXT did not parse as SELECT".to_string(),
            code: "XX000",
        });
    }
    Ok(PlpgsqlStmt::ReturnNext(stmt))
}

/// v2.11: find the first top-level (`paren depth 0`, outside strings /
/// comments / dollar quotes) occurrence of keyword `kw` in `s`.
/// Returns its byte position. CASE...END depth is NOT tracked, so a
/// `then` inside a CASE expression can shadow an IF's THEN — callers
/// that care (IF conditions) accept the first depth-0 hit, which is
/// correct unless the condition itself opens with a CASE expression.
pub(crate) fn plpgsql_top_level_kw(s: &str, kw: &str) -> Option<usize> {
    let chars: Vec<char> = s.chars().collect();
    let byte_off: Vec<usize> = s.char_indices().map(|(b, _)| b).collect();
    let mut depth: i64 = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if i + 1 < chars.len() && chars[i + 1] == c {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '-' && i + 1 < chars.len() && chars[i + 1] == '-' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        if c == '$' {
            if let Some(next) = plpgsql_dollar_skip(&chars, i) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
        if depth == 0 && (c.is_alphabetic() || c == '_') {
            // Try a word match at i.
            let b = byte_off[i];
            if s[b..].len() >= kw.len() && s[b..b + kw.len()].eq_ignore_ascii_case(kw) {
                let after_ok = i + kw.len() >= chars.len()
                    || !(chars[i + kw.len()].is_alphanumeric() || chars[i + kw.len()] == '_');
                let before_ok = i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
                if after_ok && before_ok {
                    return Some(b);
                }
            }
        }
        i += 1;
    }
    None
}

/// v2.11: find a top-level assignment operator (`:=` or a bare `=`
/// that is not part of `>=` / `<=` / `<>` / `!=` / `==`) in `s`,
/// outside strings/parens. Returns (byte index, operator length).
pub(crate) fn plpgsql_find_assign_op(s: &str) -> Option<(usize, usize)> {
    if let Some(p) = plpgsql_find_assign(s) {
        return Some((p, 2));
    }
    let chars: Vec<char> = s.chars().collect();
    let byte_off: Vec<usize> = s.char_indices().map(|(b, _)| b).collect();
    let mut depth: i64 = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if i + 1 < chars.len() && chars[i + 1] == c {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '$' {
            if let Some(next) = plpgsql_dollar_skip(&chars, i) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            '=' if depth == 0 => {
                let prev = if i == 0 { ' ' } else { chars[i - 1] };
                let next = chars.get(i + 1).copied().unwrap_or(' ');
                if !matches!(prev, '<' | '>' | '!' | '=' | ':') && next != '=' {
                    return Some((byte_off[i], 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// v2.11: strip leading `--` line comments and whitespace from a
/// plpgsql text fragment (the statement splitter keeps comments
/// attached to the following statement).
pub(crate) fn plpgsql_strip_comments(s: &str) -> &str {
    let mut t = s;
    loop {
        let u = t.trim_start();
        if let Some(rest) = u.strip_prefix("--") {
            match rest.find('\n') {
                Some(i) => {
                    t = &rest[i + 1..];
                }
                None => return "",
            }
        } else if let Some(rest) = u.strip_prefix("/*") {
            match rest.find("*/") {
                Some(i) => {
                    t = &rest[i + 2..];
                }
                None => return "",
            }
        } else {
            return u;
        }
    }
}

/// v1.03/v2.11: parse one declaration (trailing `;` already split
/// off). Full pl_gram.y decl_statement grammar: `[CONSTANT] name
/// type [COLLATE x] [NOT NULL] [{:=|=|DEFAULT} expr]`, `name ALIAS
/// FOR $n|name`, and `name CURSOR [(args)] FOR query` (a refcursor
/// placeholder; cursor machinery is held back).
pub(crate) fn parse_plpgsql_decl(text: &str) -> Result<PlpgsqlDecl, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let mut t = text.trim();
    // CONSTANT may precede the name (pl_gram.y allows both orders;
    // the post-type position is stripped with the type cleanup).
    let mut is_constant = false;
    if let Some(r) = plpgsql_strip_kw(t, "constant") {
        is_constant = true;
        t = r.trim_start();
    }
    let (name, rest) =
        split_ident(t).ok_or_else(|| syntax(format!("bad variable declaration: {}", t)))?;
    let mut rest = rest.trim();
    if let Some(r) = plpgsql_strip_kw(rest, "constant") {
        is_constant = true;
        rest = r.trim_start();
    }
    // ALIAS FOR <target>.
    if plpgsql_starts_with_kw(rest, "alias") {
        let r = plpgsql_strip_kw(rest, "alias").unwrap_or("");
        let r = plpgsql_strip_kw(r.trim_start(), "for")
            .ok_or_else(|| syntax(format!("ALIAS declaration needs FOR: {}", t)))?;
        let (target, tail) = split_ident(r.trim())
            .ok_or_else(|| syntax(format!("ALIAS declaration needs a target: {}", t)))?;
        if !tail.trim().is_empty() {
            return Err(syntax(format!(
                "junk after ALIAS target in declaration: {}",
                t
            )));
        }
        return Ok(PlpgsqlDecl {
            name,
            type_name: String::new(),
            default: None,
            alias_for: Some(target),
            is_cursor: false,
            implicit: false,
            alias_slot: None,
            cursor_query: None,
            cursor_params: Vec::new(),
            cursor_scroll: None,
            is_constant: false,
            collation: None,
            not_null: false,
            typmod: None,
        });
    }
    // CURSOR declaration (v2.12, full form): `name [SCROLL | NO
    // SCROLL] CURSOR [(param type, ...)] FOR <query>`; also plain
    // `name refcursor` falls through to the ordinary path below.
    {
        let mut r2 = rest;
        let mut scroll: Option<bool> = None;
        if plpgsql_starts_with_kw(r2, "scroll") {
            scroll = Some(true);
            r2 = plpgsql_strip_kw(r2, "scroll").unwrap_or("").trim_start();
        } else if plpgsql_starts_with_kw(r2, "no") {
            let after_no = plpgsql_strip_kw(r2, "no").unwrap_or("").trim_start();
            if plpgsql_starts_with_kw(after_no, "scroll") {
                scroll = Some(false);
                r2 = plpgsql_strip_kw(after_no, "scroll")
                    .unwrap_or("")
                    .trim_start();
            }
        }
        if plpgsql_starts_with_kw(r2, "cursor") {
            let mut r3 = plpgsql_strip_kw(r2, "cursor")
                .unwrap_or("")
                .trim_start()
                .to_string();
            let mut cursor_params: Vec<(String, String)> = Vec::new();
            if r3.starts_with('(') {
                let close = plpgsql_matching_paren(&r3)
                    .ok_or_else(|| syntax(format!("unbalanced cursor parameters: {}", t)))?;
                let inside = r3[1..close].trim().to_string();
                if !inside.is_empty() {
                    for part in split_top_level_commas(&inside) {
                        let part = part.trim();
                        if part.is_empty() {
                            continue;
                        }
                        let (pname, ptype) = split_ident(part)
                            .ok_or_else(|| syntax(format!("bad cursor parameter: {}", part)))?;
                        let ptype = ptype.trim().to_string();
                        if ptype.is_empty() {
                            return Err(syntax(format!(
                                "cursor parameter \"{}\" needs a type",
                                pname
                            )));
                        }
                        cursor_params.push((pname, ptype));
                    }
                }
                r3 = r3[close + 1..].trim_start().to_string();
            }
            let r3 = plpgsql_strip_kw(&r3, "for")
                .ok_or_else(|| syntax(format!("cursor declaration needs FOR: {}", t)))?;
            let query_text = r3.trim().trim_end_matches(';').trim();
            let query = parse_statement(query_text).map_err(|e| SqlError {
                message: format!("syntax error in cursor query: {}", e.message),
                code: "42601",
            })?;
            if !matches!(query, Stmt::Select(_)) {
                return Err(syntax("cursor query is not a SELECT".to_string()));
            }
            return Ok(PlpgsqlDecl {
                name,
                type_name: "refcursor".to_string(),
                default: None,
                alias_for: None,
                is_cursor: true,
                implicit: false,
                alias_slot: None,
                cursor_query: Some(Box::new(query)),
                cursor_params,
                cursor_scroll: scroll,
                is_constant,
                collation: None,
                not_null: false,
                typmod: None,
            });
        }
    }
    // Split off an initializer: `:= expr`, `= expr`, or
    // `DEFAULT expr` at top level.
    let (type_part, default) = match plpgsql_find_assign_op(rest) {
        Some((pos, oplen)) => {
            let expr = rest[pos + oplen..].trim();
            if expr.is_empty() {
                return Err(syntax(format!(
                    "declaration of \"{}\" has an empty initializer",
                    name
                )));
            }
            let stmt = parse_statement(&format!("SELECT {}", expr)).map_err(|e| SqlError {
                message: format!("syntax error in declaration initializer: {}", e.message),
                code: "42601",
            })?;
            if !matches!(stmt, Stmt::Select(_)) {
                return Err(syntax(
                    "declaration initializer did not parse as an expression".to_string(),
                ));
            }
            (&rest[..pos], Some(stmt))
        }
        None => match plpgsql_top_level_kw(rest, "default") {
            Some(pos) => {
                let expr = rest[pos + 7..].trim();
                if expr.is_empty() {
                    return Err(syntax(format!(
                        "declaration of \"{}\" has an empty DEFAULT",
                        name
                    )));
                }
                let stmt = parse_statement(&format!("SELECT {}", expr)).map_err(|e| SqlError {
                    message: format!("syntax error in declaration DEFAULT: {}", e.message),
                    code: "42601",
                })?;
                if !matches!(stmt, Stmt::Select(_)) {
                    return Err(syntax(
                        "declaration DEFAULT did not parse as an expression".to_string(),
                    ));
                }
                (&rest[..pos], Some(stmt))
            }
            None => (rest, None),
        },
    };
    // Clean the type text: drop NOT NULL / CONSTANT / COLLATE <name>.
    // v2.22: the COLLATE name is KEPT (decl_collation) — a declared
    // variable collation drives body collation propagation.
    // v2.45: NOT NULL is kept too (decl_not_null).
    let mut decl_collation: Option<String> = None;
    let mut decl_not_null = false;
    let mut ty = type_part.trim().to_string();
    loop {
        let before = ty.clone();
        if let Some(p) = plpgsql_top_level_kw(&ty, "collate") {
            let after = ty[p + 7..].trim_start();
            let (cname, tail) = split_ident(after).unwrap_or((String::new(), after));
            if !cname.is_empty() && decl_collation.is_none() {
                decl_collation = Some(cname);
            }
            ty = format!("{}{}", &ty[..p], tail).trim().to_string();
        }
        for kw in ["not null", "constant"] {
            if let Some(p) = find_top_level_phrase(&ty, kw) {
                if kw == "not null" {
                    decl_not_null = true;
                }
                ty = format!("{}{}", &ty[..p], &ty[p + kw.len()..])
                    .trim()
                    .to_string();
            }
        }
        if ty == before {
            break;
        }
    }
    let ty = ty.split_whitespace().collect::<Vec<_>>().join(" ");
    // v2.45: trailing array-dimension groups (`[1]`, `[]`, `[2][3]`)
    // come off first — the type is the element type's array either
    // way (PG19 does not make dimensions part of the type), and a
    // dimension after a typmod (`numeric(4,2)[1]`) previously left
    // the whole text unresolvable (42704 at CREATE).
    let mut ty = ty;
    let mut is_array = false;
    loop {
        let t = ty.trim_end();
        if !t.ends_with(']') {
            break;
        }
        let Some(open) = t.rfind('[') else { break };
        let inside = &t[open + 1..t.len() - 1];
        if !inside.chars().all(|c| c.is_ascii_digit()) {
            break;
        }
        is_array = true;
        ty = t[..open].trim_end().to_string();
    }
    // v2.11: a trailing typmod (`char(2)`, `numeric(10,2)`,
    // `varchar(10)`) is not part of the type name the catalog
    // resolves; drop it from `type_name` — but v2.45 retains it on
    // the decl (decl_typmod) because PG19 enforces it when a value
    // is assigned to the variable (element coercion included).
    let mut decl_typmod: Option<(u32, i32)> = None;
    let ty = if ty.ends_with(')') {
        match ty.rfind('(') {
            Some(p)
                if ty[p + 1..ty.len() - 1]
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == ',' || c == ' ') =>
            {
                let parts: Vec<&str> = ty[p + 1..ty.len() - 1].split(',').collect();
                if let Ok(prec) = parts[0].trim().parse::<u32>() {
                    let scale = parts
                        .get(1)
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .unwrap_or(0);
                    decl_typmod = Some((prec, scale));
                }
                ty[..p].trim_end().to_string()
            }
            _ => ty,
        }
    } else {
        ty
    };
    let ty = if is_array && !ty.is_empty() {
        format!("{}[]", ty)
    } else {
        ty
    };
    if ty.is_empty() {
        return Err(syntax(format!("declaration of \"{}\" needs a type", name)));
    }
    Ok(PlpgsqlDecl {
        name,
        type_name: ty,
        default,
        alias_for: None,
        is_cursor: false,
        implicit: false,
        alias_slot: None,
        cursor_query: None,
        cursor_params: Vec::new(),
        cursor_scroll: None,
        is_constant,
        collation: decl_collation,
        not_null: decl_not_null,
        typmod: decl_typmod,
    })
}

/// v2.12: byte index of the `)` matching the `(` at byte 0 of `s`
/// (string literals, quoted identifiers, line comments, and dollar
/// quotes skipped). Used for cursor parameter lists and OPEN /
/// FOR-over-cursor argument lists.
pub(crate) fn plpgsql_matching_paren(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.first() != Some(&b'(') {
        return None;
    }
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\'' {
                        if i + 1 < b.len() && b[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some(i - 1);
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// v2.11: byte position of a top-level two-word phrase (`not null`)
/// in `s`, or None. Built on the single-keyword scanner: the first
/// word must be followed by the second as the next word.
pub(crate) fn find_top_level_phrase(s: &str, phrase: &str) -> Option<usize> {
    let mut words = phrase.split_whitespace();
    let first = words.next()?;
    let second = words.next()?;
    let mut from = 0;
    while let Some(rel) = plpgsql_top_level_kw(&s[from..], first) {
        let p = from + rel;
        let after = s[p + first.len()..].trim_start();
        if after.len() >= second.len()
            && after[..second.len()].eq_ignore_ascii_case(second)
            && after[second.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        {
            return Some(p);
        }
        from = p + first.len();
    }
    None
}

/// v1.03/v2.11: parse a `DECLARE` section (text between `DECLARE` and
/// the `BEGIN` that opens the body block). An empty section is legal
/// (PG19: `DECLARE BEGIN ...`).
pub(crate) fn parse_plpgsql_decls(decl_text: &str) -> Result<Vec<PlpgsqlDecl>, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let mut decls = Vec::new();
    for chunk in split_plpgsql_chunks(decl_text) {
        let t = chunk.trim();
        if t.is_empty() {
            continue;
        }
        let decl = parse_plpgsql_decl(t)?;
        if decls.iter().any(|d: &PlpgsqlDecl| d.name == decl.name) {
            return Err(syntax(format!(
                "duplicate variable declaration: \"{}\"",
                decl.name
            )));
        }
        decls.push(decl);
    }
    Ok(decls)
}

/// v2.11: count occurrences of the two-word sequence `end <kw>` at
/// word boundaries outside strings in one chunk (e.g. `end if`).
pub(crate) fn plpgsql_count_end_kw(s: &str, kw: &str) -> usize {
    let mut n = 0;
    for p in plpgsql_kw_positions(s, "end") {
        let rest = s[p + 3..].trim_start();
        if plpgsql_starts_with_kw(rest, kw) {
            n += 1;
        }
    }
    n
}

/// v2.11: which compound construct a gather is collecting.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum GatherKind {
    If,
    Loop,
    Block,
    Case,
}

/// v2.11: (opens, closes) contributed by one chunk for `kind`.
/// Heuristics mirror the chunk grammar: a nested construct always
/// starts at a statement boundary, hence inside some chunk at a
/// keyword position the token scanners can see (strings skipped).
pub(crate) fn gather_delta(chunk: &str, kind: GatherKind) -> (usize, usize) {
    match kind {
        GatherKind::If => {
            let ends = plpgsql_count_end_kw(chunk, "if");
            let opens = plpgsql_kw_positions(chunk, "if").len().saturating_sub(ends);
            (opens, ends)
        }
        GatherKind::Loop => {
            let ends = plpgsql_count_end_kw(chunk, "loop");
            let opens = plpgsql_kw_positions(chunk, "loop")
                .len()
                .saturating_sub(ends);
            (opens, ends)
        }
        GatherKind::Block => {
            let opens = plpgsql_kw_positions(chunk, "begin").len();
            let end_total = plpgsql_kw_positions(chunk, "end").len();
            let suffixed = plpgsql_count_end_kw(chunk, "if")
                + plpgsql_count_end_kw(chunk, "loop")
                + plpgsql_count_end_kw(chunk, "case");
            (opens, end_total.saturating_sub(suffixed))
        }
        GatherKind::Case => {
            let ends = plpgsql_count_end_kw(chunk, "case");
            let opens = plpgsql_kw_positions(chunk, "case")
                .len()
                .saturating_sub(ends);
            (opens, ends)
        }
    }
}

/// v2.11: given chunks and the index of a compound statement's first
/// chunk, return the index of its closing chunk. Depth is tracked
/// with `gather_delta`; a block written as `DECLARE ...; BEGIN ...`
/// only opens at its BEGIN chunk, so scanning continues until some
/// opener has been seen.
pub(crate) fn gather_construct(chunks: &[String], start: usize, kind: GatherKind) -> usize {
    let mut depth: i64 = 0;
    let mut seen = false;
    let mut j = start;
    while j < chunks.len() {
        let (o, c) = gather_delta(&chunks[j], kind);
        depth += o as i64;
        if depth > 0 {
            seen = true;
        }
        depth -= c as i64;
        if seen && depth <= 0 {
            return j;
        }
        j += 1;
    }
    chunks.len().saturating_sub(1)
}

/// v2.11: split a plpgsql text into trimmed, comment-stripped,
/// non-empty statement chunks.
pub(crate) fn plpgsql_chunks(text: &str) -> Vec<String> {
    split_plpgsql_chunks(text)
        .iter()
        .map(|c| plpgsql_strip_comments(c).trim().to_string())
        .filter(|c| !c.is_empty())
        .collect()
}

/// v2.11: push a statement onto a list. Statements after a RETURN
/// are kept (PG treats them as unreachable dead code; the executor
/// returns at the RETURN before reaching them).
pub(crate) fn plpgsql_push_stmt2(
    stmts: &mut Vec<PlpgsqlStmt>,
    stmt: PlpgsqlStmt,
    ctx: &str,
) -> Result<(), SqlError> {
    let _ = ctx;
    stmts.push(stmt);
    Ok(())
}

/// v2.11: parse an IF/CASE/WHILE condition: an expression evaluated
/// as a query, stored as a `SELECT <text>` statement (the FROM-splice
/// form `count(*) = 0 FROM t` is then an ordinary SELECT).
pub(crate) fn parse_plpgsql_cond(text: &str) -> Result<Stmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = plpgsql_strip_comments(text).trim();
    if t.is_empty() {
        return Err(syntax("empty condition".to_string()));
    }
    let stmt = parse_statement(&format!("SELECT {}", t)).map_err(|e| SqlError {
        message: format!("syntax error in condition: {}", e.message),
        code: "42601",
    })?;
    if !matches!(stmt, Stmt::Select(_)) {
        return Err(syntax(
            "condition did not parse as an expression".to_string(),
        ));
    }
    Ok(stmt)
}

/// v2.11: parse an INTO / assignment target: `name`, `name.field`,
/// or `$n`.
pub(crate) fn parse_pl_target(s: &str) -> Result<PlTarget, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = s.trim();
    if let Some(digits) = t.strip_prefix('$') {
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let n: u32 = digits
                .parse()
                .map_err(|_| syntax(format!("bad parameter target: {}", t)))?;
            return Ok(PlTarget::Param(n));
        }
    }
    let (name, rest) = split_ident(t).ok_or_else(|| syntax(format!("bad target: {}", t)))?;
    let rest = rest.trim();
    if rest.is_empty() {
        return Ok(PlTarget::Var(name));
    }
    if let Some(f) = rest.strip_prefix('.') {
        let (field, tail) = split_ident(f).ok_or_else(|| syntax(format!("bad target: {}", t)))?;
        if !tail.trim().is_empty() {
            return Err(syntax(format!("bad target: {}", t)));
        }
        return Ok(PlTarget::Field(name, field));
    }
    Err(syntax(format!("bad target: {}", t)))
}

/// v2.11: make sure a FOR loop variable has a declaration: PG
/// auto-declares it (integer for range loops, record for query
/// loops). An existing declaration (or a same-named argument, which
/// the CREATE-time map resolves first) is left alone.
pub(crate) fn ensure_loop_decl(decls: &mut Vec<PlpgsqlDecl>, var: &str, type_name: &str) {
    if decls.iter().any(|d| d.name == var) {
        return;
    }
    decls.push(PlpgsqlDecl {
        name: var.to_string(),
        type_name: type_name.to_string(),
        default: None,
        alias_for: None,
        is_cursor: false,
        implicit: true,
        alias_slot: None,
        cursor_query: None,
        cursor_params: Vec::new(),
        cursor_scroll: None,
        is_constant: false,
        collation: None,
        not_null: false,
        typmod: None,
    });
}

/// v2.11: parse a statement list from raw text (the body of a block,
/// branch, or loop). Compound statements (IF / FOR / WHILE / LOOP /
/// CASE / nested blocks) span several `;`-chunks and are gathered
/// before parsing; everything else is one chunk.
pub(crate) fn parse_plpgsql_stmt_list(
    text: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<Vec<PlpgsqlStmt>, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let chunks = plpgsql_chunks(text);
    let mut out: Vec<PlpgsqlStmt> = Vec::new();
    let mut i = 0;
    while i < chunks.len() {
        let c = chunks[i].as_str();
        if plpgsql_starts_with_kw(c, "if") {
            let e = gather_construct(&chunks, i, GatherKind::If);
            let raw = chunks[i..=e].join(";\n");
            let stmt = parse_plpgsql_if(&raw, decls)?;
            plpgsql_push_stmt2(&mut out, stmt, "body")?;
            i = e + 1;
        } else if plpgsql_starts_with_kw(c, "foreach") {
            let e = gather_construct(&chunks, i, GatherKind::Loop);
            let raw = chunks[i..=e].join(";\n");
            let stmt = parse_plpgsql_foreach(&raw, decls)?;
            plpgsql_push_stmt2(&mut out, stmt, "body")?;
            i = e + 1;
        } else if plpgsql_starts_with_kw(c, "for") {
            let e = gather_construct(&chunks, i, GatherKind::Loop);
            let raw = chunks[i..=e].join(";\n");
            let stmt = parse_plpgsql_for(&raw, decls)?;
            plpgsql_push_stmt2(&mut out, stmt, "body")?;
            i = e + 1;
        } else if plpgsql_starts_with_kw(c, "while") {
            let e = gather_construct(&chunks, i, GatherKind::Loop);
            let raw = chunks[i..=e].join(";\n");
            let stmt = parse_plpgsql_while(&raw, decls)?;
            plpgsql_push_stmt2(&mut out, stmt, "body")?;
            i = e + 1;
        } else if plpgsql_starts_with_kw(c, "loop") {
            let e = gather_construct(&chunks, i, GatherKind::Loop);
            let raw = chunks[i..=e].join(";\n");
            let inner = plpgsql_strip_kw(plpgsql_strip_comments(&raw), "loop")
                .ok_or_else(|| syntax("expected LOOP".to_string()))?;
            let inner = plpgsql_strip_end_loop(inner.trim())
                .ok_or_else(|| syntax("LOOP without END LOOP".to_string()))?;
            let body = parse_plpgsql_stmt_list(inner, decls)?;
            plpgsql_push_stmt2(&mut out, PlpgsqlStmt::Loop { body }, "body")?;
            i = e + 1;
        } else if plpgsql_starts_with_kw(c, "case") {
            let e = gather_construct(&chunks, i, GatherKind::Case);
            let raw = chunks[i..=e].join(";\n");
            let stmt = parse_plpgsql_case(&raw, decls)?;
            plpgsql_push_stmt2(&mut out, stmt, "body")?;
            i = e + 1;
        } else if plpgsql_starts_with_kw(c, "begin")
            || plpgsql_starts_with_kw(c, "declare")
            || c.starts_with("<<")
        {
            let e = gather_construct(&chunks, i, GatherKind::Block);
            let raw = chunks[i..=e].join(";\n");
            let stmt = parse_plpgsql_block(&raw, decls)?;
            plpgsql_push_stmt2(&mut out, stmt, "body")?;
            i = e + 1;
        } else if plpgsql_starts_with_kw(c, "exception") || plpgsql_starts_with_kw(c, "when") {
            return Err(syntax(format!(
                "misplaced {} in plpgsql body",
                if plpgsql_starts_with_kw(c, "when") {
                    "WHEN"
                } else {
                    "EXCEPTION"
                }
            )));
        } else {
            let stmt = parse_plpgsql_stmt(c)?;
            plpgsql_push_stmt2(&mut out, stmt, "body")?;
            i += 1;
        }
    }
    Ok(out)
}

/// v2.11: parse the contents of one block (the text between BEGIN
/// and its matching END): statements plus the optional EXCEPTION
/// section. Used for the function body itself and for nested blocks.
pub(crate) fn parse_plpgsql_block_contents(
    text: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<(Vec<PlpgsqlStmt>, Vec<PlpgsqlHandler>), SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let chunks = plpgsql_chunks(text);
    // Find a top-level EXCEPTION chunk: cumulative construct depth
    // across all four families must be zero before it.
    let mut exc_idx: Option<usize> = None;
    let mut depth: i64 = 0;
    for (j, c) in chunks.iter().enumerate() {
        if depth == 0 && plpgsql_starts_with_kw(c, "exception") {
            exc_idx = Some(j);
            break;
        }
        for kind in [
            GatherKind::If,
            GatherKind::Loop,
            GatherKind::Block,
            GatherKind::Case,
        ] {
            let (o, cl) = gather_delta(c, kind);
            depth += o as i64 - cl as i64;
        }
    }
    let (stmt_chunks, handler_chunks): (&[String], &[String]) = match exc_idx {
        Some(j) => (&chunks[..j], &chunks[j..]),
        None => (&chunks[..], &[]),
    };
    let stmts = parse_plpgsql_stmt_list(&stmt_chunks.join(";\n"), decls)?;
    let mut handlers: Vec<PlpgsqlHandler> = Vec::new();
    if !handler_chunks.is_empty() {
        // First chunk is EXCEPTION (possibly with a WHEN attached).
        let mut groups: Vec<(Vec<String>, Vec<String>)> = Vec::new();
        let mut first = handler_chunks[0].clone();
        if let Some(after) = plpgsql_strip_kw(&first, "exception") {
            let after = after.trim().to_string();
            first = after;
        }
        let mut pending: Vec<String> = if first.is_empty() {
            Vec::new()
        } else {
            vec![first]
        };
        // v2.45: a WHEN only opens a new handler group at construct
        // depth 0 — a nested block inside a handler has its own
        // EXCEPTION/WHEN chunks, which are handler-body content
        // (excpt_test3's nested BEGIN..EXCEPTION inside a handler).
        let mut hdepth: i64 = 0;
        for c in pending.drain(..).chain(handler_chunks[1..].iter().cloned()) {
            if hdepth == 0 && plpgsql_starts_with_kw(&c, "when") {
                groups.push((Vec::new(), Vec::new()));
                let (sqlstates, frag) = parse_plpgsql_when_header(&c)?;
                groups.last_mut().unwrap().0 = sqlstates;
                if let Some(f) = frag {
                    groups.last_mut().unwrap().1.push(f);
                }
            } else {
                match groups.last_mut() {
                    Some(g) => g.1.push(c.clone()),
                    None => return Err(syntax("expected WHEN after EXCEPTION".to_string())),
                }
            }
            for kind in [
                GatherKind::If,
                GatherKind::Loop,
                GatherKind::Block,
                GatherKind::Case,
            ] {
                let (o, cl) = gather_delta(&c, kind);
                hdepth += o as i64 - cl as i64;
            }
        }
        if groups.is_empty() {
            return Err(syntax("EXCEPTION section without WHEN clause".to_string()));
        }
        for (sqlstates, parts) in groups {
            let body = parse_plpgsql_stmt_list(&parts.join(";\n"), decls)?;
            handlers.push(PlpgsqlHandler {
                sqlstates,
                stmts: body,
            });
        }
    }
    Ok((stmts, handlers))
}

/// v2.11: parse a WHEN header chunk (`when <conds> then [frag]`):
/// returns the trapped SQLSTATEs and the first body fragment after
/// THEN (the rest of the handler's statements arrive as following
/// chunks). Generalizes the v1.01 `parse_plpgsql_when`, which only
/// allowed a single statement.
pub(crate) fn parse_plpgsql_when_header(
    chunk: &str,
) -> Result<(Vec<String>, Option<String>), SqlError> {
    let rest = plpgsql_strip_kw(chunk, "when").ok_or_else(|| SqlError {
        message: "expected WHEN".to_string(),
        code: "42601",
    })?;
    let mut sqlstates = Vec::new();
    let mut p = rest;
    loop {
        let (codes, restp) = parse_plpgsql_condition(p)?;
        sqlstates.extend(codes);
        p = restp.trim_start();
        if let Some(after) = plpgsql_strip_kw(p, "or") {
            p = after;
            continue;
        }
        break;
    }
    let after = plpgsql_strip_kw(p, "then").ok_or_else(|| SqlError {
        message: "expected THEN in WHEN clause".to_string(),
        code: "42601",
    })?;
    let frag = after.trim();
    Ok((
        sqlstates,
        if frag.is_empty() {
            None
        } else {
            Some(frag.to_string())
        },
    ))
}

/// v2.11: strip the trailing `END [label]` of a block body text.
pub(crate) fn plpgsql_strip_outer_end<'a>(
    text: &'a str,
    label: Option<&str>,
) -> Result<&'a str, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    // A trailing `;` after the final END is fine (the v1.01 chunk
    // splitter dropped it with the empty trailing chunk).
    let t = text.trim_end().trim_end_matches(';').trim_end();
    if let Some(inner) = plpgsql_strip_end(t) {
        return Ok(inner);
    }
    // `END <label>` form: strip the label word, then END.
    if let Some(l) = label {
        if t.len() > l.len() && t[t.len() - l.len()..].eq_ignore_ascii_case(l) {
            let before = t[..t.len() - l.len()].trim_end();
            if let Some(inner) = plpgsql_strip_end(before) {
                return Ok(inner);
            }
        }
    }
    Err(syntax("plpgsql body must end with END".to_string()))
}

/// v2.11: parse an `IF ... END IF` raw span (chunks re-joined).
pub(crate) fn parse_plpgsql_if(
    raw: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = plpgsql_strip_comments(raw).trim().to_string();
    let rest = plpgsql_strip_kw(&t, "if")
        .ok_or_else(|| syntax("expected IF".to_string()))?
        .to_string();
    let then_pos =
        plpgsql_top_level_kw(&rest, "then").ok_or_else(|| syntax("IF without THEN".to_string()))?;
    let first_cond = rest[..then_pos].trim().to_string();
    let after = rest[then_pos + 4..].to_string();
    // Split the remainder into segments at depth-0 ELSIF / ELSE,
    // terminated by the depth-0 END IF chunk.
    let chunks = plpgsql_chunks(&after);
    let mut segments: Vec<(Option<String>, Vec<String>)> = vec![(None, Vec::new())];
    let mut depth: i64 = 0;
    for c in &chunks {
        if depth == 0 && plpgsql_starts_with_kw(c, "elsif") {
            segments.push((Some(c.clone()), Vec::new()));
            continue;
        }
        if depth == 0 && plpgsql_starts_with_kw(c, "else") {
            segments.push((Some(c.clone()), Vec::new()));
            continue;
        }
        if depth == 0 && plpgsql_count_end_kw(c, "if") > 0 {
            break;
        }
        let (o, cl) = gather_delta(c, GatherKind::If);
        depth += o as i64 - cl as i64;
        segments.last_mut().unwrap().1.push(c.clone());
    }
    let mut branches: Vec<(Stmt, Vec<PlpgsqlStmt>)> = Vec::new();
    let mut else_body: Vec<PlpgsqlStmt> = Vec::new();
    for (idx, (header, parts)) in segments.into_iter().enumerate() {
        match header {
            None => {
                let cond = parse_plpgsql_cond(&first_cond)?;
                let body = parse_plpgsql_stmt_list(&parts.join(";\n"), decls)?;
                branches.push((cond, body));
            }
            Some(h) if idx > 0 && plpgsql_starts_with_kw(&h, "elsif") => {
                let r = plpgsql_strip_kw(&h, "elsif").unwrap_or("");
                let tp = plpgsql_top_level_kw(r, "then")
                    .ok_or_else(|| syntax("ELSIF without THEN".to_string()))?;
                let cond = parse_plpgsql_cond(r[..tp].trim())?;
                let mut all: Vec<String> = Vec::new();
                let frag = r[tp + 4..].trim();
                if !frag.is_empty() {
                    all.push(frag.to_string());
                }
                all.extend(parts);
                let body = parse_plpgsql_stmt_list(&all.join(";\n"), decls)?;
                branches.push((cond, body));
            }
            Some(h) => {
                let r = plpgsql_strip_kw(&h, "else").unwrap_or("");
                let mut all: Vec<String> = Vec::new();
                let frag = r.trim();
                if !frag.is_empty() {
                    all.push(frag.to_string());
                }
                all.extend(parts);
                else_body = parse_plpgsql_stmt_list(&all.join(";\n"), decls)?;
            }
        }
    }
    Ok(PlpgsqlStmt::If {
        branches,
        else_body,
    })
}

/// v2.11: parse a `CASE ... END CASE` raw span.
pub(crate) fn parse_plpgsql_case(
    raw: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = plpgsql_strip_comments(raw).trim().to_string();
    let rest = plpgsql_strip_kw(&t, "case")
        .ok_or_else(|| syntax("expected CASE".to_string()))?
        .trim()
        .to_string();
    // Strip the trailing END CASE.
    let low = rest.to_ascii_lowercase();
    let inner = if low.ends_with("end case") {
        rest[..rest.len() - 8].trim().to_string()
    } else {
        return Err(syntax("CASE without END CASE".to_string()));
    };
    // The operand (simple CASE) is the text before the first WHEN.
    let first_when = plpgsql_top_level_kw(&inner, "when")
        .ok_or_else(|| syntax("CASE without WHEN".to_string()))?;
    let operand = inner[..first_when].trim().to_string();
    let after = inner[first_when..].to_string();
    let chunks = plpgsql_chunks(&after);
    let mut segments: Vec<(Option<String>, Vec<String>)> = Vec::new();
    let mut depth: i64 = 0;
    for c in &chunks {
        if depth == 0 && plpgsql_starts_with_kw(c, "when") {
            segments.push((Some(c.clone()), Vec::new()));
            continue;
        }
        if depth == 0 && plpgsql_starts_with_kw(c, "else") {
            segments.push((Some(c.clone()), Vec::new()));
            continue;
        }
        let (o, cl) = gather_delta(c, GatherKind::Case);
        depth += o as i64 - cl as i64;
        match segments.last_mut() {
            Some(g) => g.1.push(c.clone()),
            None => return Err(syntax("CASE body before first WHEN".to_string())),
        }
    }
    let mut branches: Vec<(Stmt, Vec<PlpgsqlStmt>)> = Vec::new();
    let mut else_body: Vec<PlpgsqlStmt> = Vec::new();
    for (header, parts) in segments {
        let h = header.unwrap_or_default();
        if plpgsql_starts_with_kw(&h, "when") {
            let r = plpgsql_strip_kw(&h, "when").unwrap_or("");
            let tp = plpgsql_top_level_kw(r, "then")
                .ok_or_else(|| syntax("WHEN without THEN in CASE".to_string()))?;
            let val = r[..tp].trim();
            let mut all: Vec<String> = Vec::new();
            let frag = r[tp + 4..].trim();
            if !frag.is_empty() {
                all.push(frag.to_string());
            }
            all.extend(parts);
            let body = parse_plpgsql_stmt_list(&all.join(";\n"), decls)?;
            if operand.is_empty() {
                // Searched CASE: the WHEN text is the condition.
                let cond = parse_plpgsql_cond(val)?;
                branches.push((cond, body));
            } else {
                // Simple CASE: a WHEN may list several values
                // (`WHEN 2, 3 THEN`) — one branch per value, all
                // sharing the body.
                for v in split_top_level_commas(val) {
                    let cond_text = format!("({}) = ({})", operand, v.trim());
                    let cond = parse_plpgsql_cond(&cond_text)?;
                    branches.push((cond, body.clone()));
                }
            }
        } else {
            let r = plpgsql_strip_kw(&h, "else").unwrap_or("");
            let mut all: Vec<String> = Vec::new();
            let frag = r.trim();
            if !frag.is_empty() {
                all.push(frag.to_string());
            }
            all.extend(parts);
            else_body = parse_plpgsql_stmt_list(&all.join(";\n"), decls)?;
        }
    }
    Ok(PlpgsqlStmt::Case {
        branches,
        else_body,
    })
}

/// v2.11: find a top-level `..` (range operator) in `s`: byte index,
/// outside strings/parens, not part of a numeric literal like `1..2`
/// (which IS the range form — the digits are fine) and not a
/// qualified name dot.
pub(crate) fn plpgsql_top_level_dotdot(s: &str) -> Option<usize> {
    let chars: Vec<char> = s.chars().collect();
    let byte_off: Vec<usize> = s.char_indices().map(|(b, _)| b).collect();
    let mut depth: i64 = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if i + 1 < chars.len() && chars[i + 1] == c {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '$' {
            if let Some(next) = plpgsql_dollar_skip(&chars, i) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            '.' if depth == 0 && i + 1 < chars.len() && chars[i + 1] == '.' => {
                return Some(byte_off[i]);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// v2.11: parse a `FOR ... END LOOP` raw span: range form, EXECUTE
/// form, or query form (PG19 PLPGSQL_STMT_FORC / DYNFORS / FORS).
/// Undeclared loop variables are auto-declared (integer / record).
/// v2.45: parse a FOREACH statement (the full raw span, PG19
/// pl_gram.y `stmt_foreach_a`): `FOREACH <var>[, ...] [SLICE <n>]
/// IN ARRAY <expr> LOOP <body> END LOOP`.
pub(crate) fn parse_plpgsql_foreach(
    text: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = text.trim();
    let rest = plpgsql_strip_kw(t, "foreach")
        .ok_or_else(|| syntax("expected FOREACH".to_string()))?
        .trim()
        .to_string();
    // Find the LOOP that terminates the header: the first LOOP
    // position whose head parses as `<vars> [SLICE n] IN ARRAY
    // <expr>`.
    let mut found: Option<(Vec<String>, i64, Stmt, String)> = None;
    for lp in plpgsql_kw_positions(&rest, "loop") {
        let head = rest[..lp].trim();
        // Vars end at the SLICE or IN keyword.
        let (vars_text, mut tail) = match plpgsql_top_level_kw(head, "slice") {
            Some(sp) => (&head[..sp], &head[sp..]),
            None => match plpgsql_top_level_kw(head, "in") {
                Some(ip) => (&head[..ip], &head[ip..]),
                None => continue,
            },
        };
        let mut vars: Vec<String> = Vec::new();
        let mut ok = true;
        for part in vars_text.split(',') {
            let part = part.trim();
            match split_ident(part) {
                Some((name, r)) if r.trim().is_empty() => vars.push(name),
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok || vars.is_empty() {
            continue;
        }
        let mut slice: i64 = 0;
        if let Some(after) = plpgsql_strip_kw(tail, "slice") {
            let after = after.trim_start();
            let digits: String = after
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            let Ok(n) = digits.parse::<i64>() else {
                continue;
            };
            slice = n;
            tail = after[digits.len()..].trim_start();
        }
        let Some(after_in) = plpgsql_strip_kw(tail, "in") else {
            continue;
        };
        let Some(expr_text) = plpgsql_strip_kw(after_in.trim_start(), "array") else {
            continue;
        };
        let expr_text = expr_text.trim();
        let Ok(st) = parse_statement(&format!("SELECT {}", expr_text)) else {
            continue;
        };
        if !matches!(st, Stmt::Select(_)) {
            continue;
        }
        found = Some((vars, slice, st, rest[lp + 4..].trim().to_string()));
        break;
    }
    let (vars, slice, array, body_after) = found.ok_or_else(|| {
        syntax("FOREACH requires <vars> [SLICE n] IN ARRAY <expr> LOOP".to_string())
    })?;
    let inner = plpgsql_strip_end_loop(&body_after)
        .ok_or_else(|| syntax("FOREACH loop without END LOOP".to_string()))?;
    for v in &vars {
        ensure_loop_decl(decls, v, "record");
    }
    let body = parse_plpgsql_stmt_list(inner, decls)?;
    Ok(PlpgsqlStmt::Foreach {
        vars,
        slice,
        array: Box::new(array),
        body,
    })
}

pub(crate) fn parse_plpgsql_for(
    text: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = text.trim();
    let rest = plpgsql_strip_kw(t, "for").ok_or_else(|| syntax("expected FOR".to_string()))?;
    let (var, rest) =
        split_ident(rest).ok_or_else(|| syntax("FOR requires a loop variable".to_string()))?;
    let mut rest = plpgsql_strip_kw(rest.trim_start(), "in")
        .ok_or_else(|| syntax("expected IN after FOR loop variable".to_string()))?
        .trim()
        .to_string();
    let mut reverse = false;
    if plpgsql_starts_with_kw(&rest, "reverse") {
        reverse = true;
        rest = plpgsql_strip_kw(&rest, "reverse")
            .unwrap_or("")
            .trim()
            .to_string();
    }
    // Find LOOP: the source is the first LOOP-terminated prefix that
    // classifies (range / EXECUTE / query / cursor reference).
    let mut found: Option<(String, String)> = None;
    for lp in plpgsql_kw_positions(&rest, "loop") {
        let src = rest[..lp].trim().to_string();
        if src.is_empty() {
            continue;
        }
        let ok = plpgsql_top_level_dotdot(&src).is_some()
            || plpgsql_starts_with_kw(&src, "execute")
            || parse_statement(&src).is_ok()
            || parse_plpgsql_cursor_ref(&src, decls).is_some();
        if ok {
            found = Some((src, rest[lp + 4..].trim().to_string()));
            break;
        }
    }
    let (source, body_after) =
        found.ok_or_else(|| syntax("FOR requires IN <query> LOOP".to_string()))?;
    let inner = plpgsql_strip_end_loop(&body_after)
        .ok_or_else(|| syntax("FOR loop without END LOOP".to_string()))?;
    // v2.12: FOR over a cursor (PG19 PLPGSQL_STMT_FORC with a cursor
    // source): `FOR r IN c[(args)] LOOP`. The cursor must be a
    // declared bound cursor or a refcursor variable.
    if let Some((cursor, args)) = parse_plpgsql_cursor_ref(&source, decls) {
        if reverse {
            return Err(syntax(
                "FOR over a cursor does not support REVERSE".to_string(),
            ));
        }
        ensure_loop_decl(decls, &var, "record");
        let body = parse_plpgsql_stmt_list(inner, decls)?;
        return Ok(PlpgsqlStmt::ForCursor {
            var,
            cursor,
            args,
            body,
        });
    }
    // Range form.
    if let Some(dp) = plpgsql_top_level_dotdot(&source) {
        let low_text = source[..dp].trim();
        let rest2 = source[dp + 2..].trim();
        let (high_text, step_text) = match plpgsql_top_level_kw(rest2, "by") {
            Some(bp) => (rest2[..bp].trim(), Some(rest2[bp + 2..].trim())),
            None => (rest2, None),
        };
        let mk = |x: &str| -> Result<Stmt, SqlError> {
            let st = parse_statement(&format!("SELECT {}", x)).map_err(|e| SqlError {
                message: format!("syntax error in FOR bound: {}", e.message),
                code: "42601",
            })?;
            if !matches!(st, Stmt::Select(_)) {
                return Err(syntax(
                    "FOR bound did not parse as an expression".to_string(),
                ));
            }
            Ok(st)
        };
        ensure_loop_decl(decls, &var, "integer");
        let body = parse_plpgsql_stmt_list(inner, decls)?;
        return Ok(PlpgsqlStmt::ForRange {
            var,
            low: Box::new(mk(low_text)?),
            high: Box::new(mk(high_text)?),
            step: match step_text {
                Some(x) => Some(Box::new(mk(x)?)),
                None => None,
            },
            reverse,
            body,
        });
    }
    // EXECUTE form.
    if plpgsql_starts_with_kw(&source, "execute") {
        let expr_full = plpgsql_strip_kw(&source, "execute").unwrap_or("").trim();
        // v2.45: split an optional trailing USING list (PG19 allows
        // `FOR v IN EXECUTE <expr> USING <expr>, ... LOOP`).
        let (expr_text, using) = match plpgsql_top_level_kw(expr_full, "using") {
            Some(up) => {
                let mut using = Vec::new();
                for part in split_top_level_commas(expr_full[up + 5..].trim()) {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    let ust =
                        parse_statement(&format!("SELECT {}", part)).map_err(|e| SqlError {
                            message: format!("syntax error in FOR EXECUTE USING: {}", e.message),
                            code: "42601",
                        })?;
                    if !matches!(ust, Stmt::Select(_)) {
                        return Err(syntax(
                            "FOR EXECUTE USING item did not parse as an expression".to_string(),
                        ));
                    }
                    using.push(ust);
                }
                (expr_full[..up].trim(), using)
            }
            None => (expr_full, Vec::new()),
        };
        let st = parse_statement(&format!("SELECT {}", expr_text)).map_err(|e| SqlError {
            message: format!("syntax error in FOR EXECUTE: {}", e.message),
            code: "42601",
        })?;
        if !matches!(st, Stmt::Select(_)) {
            return Err(syntax(
                "FOR EXECUTE did not parse as an expression".to_string(),
            ));
        }
        ensure_loop_decl(decls, &var, "record");
        let body = parse_plpgsql_stmt_list(inner, decls)?;
        return Ok(PlpgsqlStmt::ForQuery {
            var,
            query: st,
            body,
            dynamic: true,
            using,
        });
    }
    // Query form.
    let query = parse_statement(&source).map_err(|e| SqlError {
        message: format!("syntax error in FOR loop query: {}", e.message),
        code: "42601",
    })?;
    match query {
        Stmt::Select(_) | Stmt::Explain { .. } => {}
        _ => {
            return Err(syntax(
                "FOR loop query must be SELECT or EXPLAIN".to_string(),
            ));
        }
    }
    ensure_loop_decl(decls, &var, "record");
    let body = parse_plpgsql_stmt_list(inner, decls)?;
    Ok(PlpgsqlStmt::ForQuery {
        var,
        query,
        body,
        dynamic: false,
        using: Vec::new(),
    })
}

/// v2.12: classify a FOR-loop source as a cursor reference:
/// `<name>` or `<name>(args)`. A FOR query in this grammar always
/// starts with SELECT / WITH / VALUES / TABLE or a parenthesis, so
/// a bare identifier source can only be a cursor variable —
/// declared cursor, refcursor variable, or refcursor ARGUMENT
/// (arguments are not in `decls` at parse time; the executor
/// resolves the name and errors when it is neither). DECL-checking
/// is therefore deliberately not done here.
pub(crate) fn parse_plpgsql_cursor_ref(
    src: &str,
    decls: &[PlpgsqlDecl],
) -> Option<(String, Vec<(Option<String>, Stmt)>)> {
    let _ = decls;
    let t = src.trim();
    let (name, tail) = split_ident(t)?;
    let tail = tail.trim();
    if tail.is_empty() {
        return Some((name, Vec::new()));
    }
    if tail.starts_with('(') {
        let close = plpgsql_matching_paren(tail)?;
        if !tail[close + 1..].trim().is_empty() {
            return None;
        }
        let args = parse_plpgsql_cursor_args(&tail[1..close]).ok()?;
        return Some((name, args));
    }
    None
}

/// v2.11: parse a `WHILE <cond> LOOP ... END LOOP` raw span.
pub(crate) fn parse_plpgsql_while(
    raw: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = plpgsql_strip_comments(raw).trim().to_string();
    let rest = plpgsql_strip_kw(&t, "while")
        .ok_or_else(|| syntax("expected WHILE".to_string()))?
        .to_string();
    let mut found: Option<(Stmt, String)> = None;
    for lp in plpgsql_kw_positions(&rest, "loop") {
        let cand = rest[..lp].trim();
        if cand.is_empty() {
            continue;
        }
        if let Ok(cond) = parse_plpgsql_cond(cand) {
            found = Some((cond, rest[lp + 4..].trim().to_string()));
            break;
        }
    }
    let (cond, body_after) =
        found.ok_or_else(|| syntax("WHILE requires <cond> LOOP".to_string()))?;
    let inner = plpgsql_strip_end_loop(&body_after)
        .ok_or_else(|| syntax("WHILE loop without END LOOP".to_string()))?;
    let body = parse_plpgsql_stmt_list(inner, decls)?;
    Ok(PlpgsqlStmt::While {
        cond: Box::new(cond),
        body,
    })
}

/// v2.11: parse a nested block raw span:
/// `[<<label>>] [DECLARE <decls>] BEGIN <contents> END [label]`.
pub(crate) fn parse_plpgsql_block(
    raw: &str,
    decls: &mut Vec<PlpgsqlDecl>,
) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let mut t = plpgsql_strip_comments(raw).trim().to_string();
    let mut label: Option<String> = None;
    if t.starts_with("<<") {
        let close = t
            .find(">>")
            .ok_or_else(|| syntax("unterminated block label".to_string()))?;
        let name = t[2..close].trim().to_lowercase();
        if name.is_empty() {
            return Err(syntax("empty block label".to_string()));
        }
        label = Some(name);
        t = t[close + 2..].trim().to_string();
    }
    let mut decl_idx: Vec<usize> = Vec::new();
    if plpgsql_starts_with_kw(&t, "declare") {
        let after = plpgsql_strip_kw(&t, "declare").unwrap_or("");
        let bp = plpgsql_top_level_kw(after, "begin")
            .ok_or_else(|| syntax("DECLARE section without BEGIN".to_string()))?;
        let new_decls = parse_plpgsql_decls(after[..bp].trim())?;
        for d in new_decls {
            decl_idx.push(decls.len());
            decls.push(d);
        }
        t = after[bp..].trim().to_string();
    }
    if !plpgsql_starts_with_kw(&t, "begin") {
        return Err(syntax(format!(
            "plpgsql block must start with BEGIN, got: {}",
            t.chars().take(40).collect::<String>()
        )));
    }
    let after_begin = plpgsql_strip_kw(&t, "begin").unwrap_or("");
    let inner = plpgsql_strip_outer_end(after_begin, label.as_deref())?;
    let (stmts, handlers) = parse_plpgsql_block_contents(inner, decls)?;
    Ok(PlpgsqlStmt::Block {
        label,
        decl_idx,
        stmts,
        handlers,
    })
}

/// v1.03/v2.11: reject RETURN/RETURN NEXT placement against the
/// function's declared shape (PG19 pl_comp.c `check_sql_stmt`
/// equivalents), recursing through every compound statement.
pub(crate) fn plpgsql_validate_returns(
    stmts: &[PlpgsqlStmt],
    handlers: &[PlpgsqlHandler],
    returns_set: bool,
    is_void: bool,
    has_out: bool,
) -> Result<(), SqlError> {
    fn walk(
        stmts: &[PlpgsqlStmt],
        returns_set: bool,
        is_void: bool,
        has_out: bool,
    ) -> Result<(), SqlError> {
        for s in stmts {
            match s {
                PlpgsqlStmt::Return(_) if is_void => {
                    return Err(SqlError {
                        message: "RETURN cannot have a parameter in function returning void"
                            .to_string(),
                        code: "42601",
                    });
                }
                PlpgsqlStmt::Return(_) if returns_set => {
                    return Err(SqlError {
                        message: "RETURN with a value cannot be used in a function returning set; use RETURN NEXT".to_string(),
                        code: "42601",
                    });
                }
                // v2.12 finishing (PG19 pl_gram.y make_return_stmt):
                // with OUT parameters the result row is built by
                // assigning the OUT variables; RETURN <expr> is a
                // CREATE-time error (the f1 case in plpgsql.sql).
                PlpgsqlStmt::Return(_) if has_out => {
                    return Err(SqlError {
                        message: "RETURN cannot have a parameter in function with OUT parameters"
                            .to_string(),
                        code: "42601",
                    });
                }
                PlpgsqlStmt::ReturnNext(_) if !returns_set => {
                    return Err(SqlError {
                        message: "RETURN NEXT cannot be used in a non-SETOF function".to_string(),
                        code: "42601",
                    });
                }
                // v2.12: bare RETURN NEXT appends the current output
                // row; it needs output parameters (or a SETOF shape
                // whose outputs are the table columns).
                PlpgsqlStmt::ReturnNextBare if !returns_set && !has_out => {
                    return Err(SqlError {
                        message: "RETURN NEXT without a value is only supported for OUT-parameter functions".to_string(),
                        code: "0A000",
                    });
                }
                // v2.11 fix (PG19 pl_gram.y make_return_stmt): a bare
                // RETURN is legal only in SETOF / void / OUT-param
                // functions; in a scalar function the expression is
                // mandatory and its absence is a CREATE-time syntax
                // error ("missing expression").
                PlpgsqlStmt::ReturnBare if !returns_set && !is_void && !has_out => {
                    return Err(SqlError {
                        message: "missing expression at or near \";\"".to_string(),
                        code: "42601",
                    });
                }
                PlpgsqlStmt::ReturnQuery(_) | PlpgsqlStmt::ReturnQueryExecute { .. } => {
                    if !returns_set {
                        return Err(SqlError {
                            message: "RETURN QUERY cannot be used in a non-SETOF function"
                                .to_string(),
                            code: "42601",
                        });
                    }
                }
                PlpgsqlStmt::ForQuery { body, .. }
                | PlpgsqlStmt::ForRange { body, .. }
                | PlpgsqlStmt::ForCursor { body, .. }
                | PlpgsqlStmt::While { body, .. }
                | PlpgsqlStmt::Loop { body } => walk(body, returns_set, is_void, has_out)?,
                PlpgsqlStmt::If {
                    branches,
                    else_body,
                }
                | PlpgsqlStmt::Case {
                    branches,
                    else_body,
                } => {
                    for (_, b) in branches {
                        walk(b, returns_set, is_void, has_out)?;
                    }
                    walk(else_body, returns_set, is_void, has_out)?;
                }
                PlpgsqlStmt::Block {
                    stmts, handlers, ..
                } => {
                    walk(stmts, returns_set, is_void, has_out)?;
                    for h in handlers {
                        walk(&h.stmts, returns_set, is_void, has_out)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    walk(stmts, returns_set, is_void, has_out)?;
    for h in handlers {
        walk(&h.stmts, returns_set, is_void, has_out)?;
    }
    Ok(())
}

/// v1.03/v2.11: every assignment / INTO / diagnostics target and FOR
/// loop variable must be DECLAREd (an undeclared name is 42601 at
/// CREATE, like PG's plpgsql validator). Recurses through every
/// compound statement; block-local declarations are in the flat
/// `decls` list, so name membership is the check.
pub(crate) fn plpgsql_validate_vars(
    decls: &[PlpgsqlDecl],
    stmts: &[PlpgsqlStmt],
    handlers: &[PlpgsqlHandler],
    body_label: Option<&str>,
) -> Result<(), SqlError> {
    // All block labels in the body (a label-qualified target like
    // `outer.x` names the variable `x` of the block labeled `outer`).
    fn collect_labels(stmts: &[PlpgsqlStmt], out: &mut std::collections::HashSet<String>) {
        for s in stmts {
            match s {
                PlpgsqlStmt::Block {
                    label,
                    stmts,
                    handlers,
                    ..
                } => {
                    if let Some(l) = label {
                        out.insert(l.clone());
                    }
                    collect_labels(stmts, out);
                    for h in handlers {
                        collect_labels(&h.stmts, out);
                    }
                }
                PlpgsqlStmt::ForQuery { body, .. }
                | PlpgsqlStmt::ForRange { body, .. }
                | PlpgsqlStmt::While { body, .. }
                | PlpgsqlStmt::Loop { body } => collect_labels(body, out),
                PlpgsqlStmt::If {
                    branches,
                    else_body,
                }
                | PlpgsqlStmt::Case {
                    branches,
                    else_body,
                } => {
                    for (_, b) in branches {
                        collect_labels(b, out);
                    }
                    collect_labels(else_body, out);
                }
                _ => {}
            }
        }
    }
    let mut labels: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(l) = body_label {
        labels.insert(l.to_string());
    }
    collect_labels(stmts, &mut labels);
    for h in handlers {
        collect_labels(&h.stmts, &mut labels);
    }
    fn declared(decls: &[PlpgsqlDecl], name: &str) -> bool {
        decls.iter().any(|d| d.name == name)
    }
    fn check_target(
        decls: &[PlpgsqlDecl],
        labels: &std::collections::HashSet<String>,
        t: &PlTarget,
        what: &str,
    ) -> Result<(), SqlError> {
        match t {
            PlTarget::Var(name) => {
                if !declared(decls, name) {
                    return Err(SqlError {
                        message: format!("{} \"{}\" is not declared", what, name),
                        code: "42601",
                    });
                }
                Ok(())
            }
            PlTarget::Field(name, field) => {
                // `rec.field`: rec must be declared. `label.var`:
                // the label must exist and var must be declared.
                if declared(decls, name) {
                    return Ok(());
                }
                if labels.contains(name) && declared(decls, field) {
                    return Ok(());
                }
                Err(SqlError {
                    message: format!("{} \"{}\" is not declared", what, name),
                    code: "42601",
                })
            }
            PlTarget::Param(_) => Ok(()),
        }
    }
    fn check_targets(
        decls: &[PlpgsqlDecl],
        labels: &std::collections::HashSet<String>,
        targets: &[PlTarget],
    ) -> Result<(), SqlError> {
        for t in targets {
            check_target(decls, labels, t, "INTO target")?;
        }
        Ok(())
    }
    fn walk(
        stmts: &[PlpgsqlStmt],
        decls: &[PlpgsqlDecl],
        labels: &std::collections::HashSet<String>,
    ) -> Result<(), SqlError> {
        for s in stmts {
            match s {
                PlpgsqlStmt::ForQuery { var, body, .. }
                | PlpgsqlStmt::ForRange { var, body, .. } => {
                    if !declared(decls, var) {
                        return Err(SqlError {
                            message: format!("FOR loop variable \"{}\" is not declared", var),
                            code: "42601",
                        });
                    }
                    walk(body, decls, labels)?;
                }
                PlpgsqlStmt::Assign { var, .. } => {
                    if !declared(decls, var) {
                        return Err(SqlError {
                            message: format!("assignment target \"{}\" is not declared", var),
                            code: "42601",
                        });
                    }
                }
                PlpgsqlStmt::AssignField { var, field, .. } => {
                    check_target(
                        decls,
                        labels,
                        &PlTarget::Field(var.clone(), field.clone()),
                        "assignment target",
                    )?;
                }
                PlpgsqlStmt::SelectInto { targets, .. } => check_targets(decls, labels, targets)?,
                PlpgsqlStmt::Fetch {
                    targets: Some(ts), ..
                } => {
                    check_targets(decls, labels, ts)?;
                }
                // v2.12: cursor variables are NOT checked here: a
                // cursor may be a function argument (e.g. a refcursor
                // parameter), which this validator cannot see. The
                // executor resolves the name (or the $slot form the
                // CREATE rewrite substitutes) and errors there.
                PlpgsqlStmt::ForCursor { var, body, .. } => {
                    if !declared(decls, var) {
                        return Err(SqlError {
                            message: format!("FOR loop variable \"{}\" is not declared", var),
                            code: "42601",
                        });
                    }
                    walk(body, decls, labels)?;
                }
                PlpgsqlStmt::Dml {
                    targets: Some(ts), ..
                }
                | PlpgsqlStmt::ExecuteInto {
                    targets: Some(ts), ..
                } => check_targets(decls, labels, ts)?,
                PlpgsqlStmt::GetDiagnostics { assigns, .. } => {
                    for (t, _) in assigns {
                        check_target(decls, labels, t, "GET DIAGNOSTICS target")?;
                    }
                }
                PlpgsqlStmt::While { body, .. } | PlpgsqlStmt::Loop { body } => {
                    walk(body, decls, labels)?;
                }
                PlpgsqlStmt::If {
                    branches,
                    else_body,
                }
                | PlpgsqlStmt::Case {
                    branches,
                    else_body,
                } => {
                    for (_, b) in branches {
                        walk(b, decls, labels)?;
                    }
                    walk(else_body, decls, labels)?;
                }
                PlpgsqlStmt::Block {
                    stmts, handlers, ..
                } => {
                    walk(stmts, decls, labels)?;
                    for h in handlers {
                        walk(&h.stmts, decls, labels)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    walk(stmts, decls, &labels)?;
    for h in handlers {
        walk(&h.stmts, decls, &labels)?;
    }
    Ok(())
}

/// v2.11: try to read an assignment at the very start of `t`:
/// `<target> := <rhs>` or `<target> = <rhs>` where the target is a
/// variable, a record field, or `$n`. Returns (target, rhs text).
pub(crate) fn plpgsql_try_assign(t: &str) -> Option<(PlTarget, &str)> {
    let t = t.trim();
    let (target, rest) = if let Some(d) = t.strip_prefix('$') {
        let nd = d.bytes().take_while(|b| b.is_ascii_digit()).count();
        if nd == 0 {
            return None;
        }
        let n: u32 = d[..nd].parse().ok()?;
        (PlTarget::Param(n), &d[nd..])
    } else {
        let (name, r) = split_ident(t)?;
        let r = r.trim_start();
        if let Some(f) = r.strip_prefix('.') {
            let (field, r2) = split_ident(f)?;
            (PlTarget::Field(name, field), r2)
        } else if r.starts_with('[') {
            // Subscript target: not an assignment form we build.
            return None;
        } else {
            (PlTarget::Var(name), r)
        }
    };
    let rest = rest.trim_start();
    let rhs = if let Some(x) = rest.strip_prefix(":=") {
        x
    } else if rest.starts_with('=') && !rest.starts_with("==") && !rest.starts_with("=>") {
        &rest[1..]
    } else {
        return None;
    };
    let rhs = rhs.trim();
    if rhs.is_empty() {
        return None;
    }
    Some((target, rhs))
}

/// v2.45: parse a subscript assignment target:
/// `<var>[<idx>, ...] := <expr>` or `<var>.<field>[<idx>] := <expr>`.
/// Returns None when the text is not of that shape (the caller's
/// other assignment forms then apply).
pub(crate) fn parse_plpgsql_subscript_assign(t: &str) -> Option<Result<PlpgsqlStmt, SqlError>> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = t.trim();
    let (name, r) = split_ident(t)?;
    let r = r.trim_start();
    let (field, r) = if let Some(f) = r.strip_prefix('.') {
        let (field, r2) = split_ident(f)?;
        (Some(field), r2.trim_start())
    } else {
        (None, r)
    };
    if !r.starts_with('[') {
        return None;
    }
    // v2.45: chained bracket groups `a[i][j] := ...` — scan one
    // group at a time (string-aware, bracket-depth aware) and
    // collect every index before the assignment operator.
    let mut indices = Vec::new();
    let mut rest = r;
    let rhs = loop {
        let chars: Vec<char> = rest.chars().collect();
        let mut depth = 0i32;
        let mut close: Option<usize> = None;
        let mut i = 0usize;
        let mut byte_pos: Vec<usize> = rest.char_indices().map(|(b, _)| b).collect();
        byte_pos.push(rest.len());
        while i < chars.len() {
            match chars[i] {
                '\'' => {
                    i += 1;
                    while i < chars.len() {
                        if chars[i] == '\'' {
                            if i + 1 < chars.len() && chars[i + 1] == '\'' {
                                i += 2;
                                continue;
                            }
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
                '[' => {
                    depth += 1;
                    i += 1;
                }
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        let close = close?;
        let idx_text = &rest[byte_pos[1]..byte_pos[close]];
        for part in split_top_level_commas(idx_text) {
            let part = part.trim();
            if part.is_empty() {
                return Some(Err(syntax("empty subscript in assignment".to_string())));
            }
            match parse_statement(&format!("SELECT {}", part)) {
                Ok(st @ Stmt::Select(_)) => indices.push(st),
                _ => {
                    return Some(Err(syntax(format!(
                        "syntax error in subscript: {}",
                        part.chars().take(40).collect::<String>()
                    ))));
                }
            }
        }
        let after = rest[byte_pos[close] + 1..].trim_start();
        if after.starts_with('[') {
            rest = after;
            continue;
        }
        if let Some(x) = after.strip_prefix(":=") {
            break x;
        } else if after.starts_with('=') && !after.starts_with("==") && !after.starts_with("=>") {
            break &after[1..];
        } else {
            return None;
        }
    };
    let rhs = rhs.trim();
    if rhs.is_empty() {
        return None;
    }
    let stmt = match parse_statement(&format!("SELECT {}", rhs)) {
        Ok(st @ Stmt::Select(_)) => st,
        _ => {
            return Some(Err(syntax(
                "assignment expression did not parse as SELECT".to_string(),
            )));
        }
    };
    Some(Ok(PlpgsqlStmt::AssignSubscript {
        var: name,
        field,
        indices,
        select: stmt,
    }))
}

/// v2.11: parse a SELECT-with-INTO statement text (`SELECT ...` or
/// `WITH ... SELECT ...`). Returns None when the text has no
/// top-level INTO (the caller then treats it as a bare query).
pub(crate) fn parse_plpgsql_select_into(t: &str) -> Option<Result<PlpgsqlStmt, SqlError>> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let pos = plpgsql_top_level_kw(t, "into")?;
    let before = t[..pos].trim();
    let mut after = t[pos + 4..].trim_start();
    let mut strict = false;
    if plpgsql_starts_with_kw(after, "strict") {
        strict = true;
        after = plpgsql_strip_kw(after, "strict").unwrap_or("").trim_start();
    }
    // PG19 read_into_target: the target list is one datum followed
    // by comma-separated datums only; the first token that is not
    // part of that list resumes the query's select list (so
    // `SELECT INTO b bal FROM t` targets `b` and selects `bal`, and
    // `SELECT INTO rec * FROM t` targets `rec` and selects `*`).
    let bytes = after.as_bytes();
    let mut i = 0usize;
    let mut targets = Vec::new();
    loop {
        while i < after.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < after.len()
            && (bytes[i].is_ascii_alphanumeric()
                || bytes[i] == b'_'
                || bytes[i] == b'.'
                || bytes[i] == b'$')
        {
            i += 1;
        }
        let tok = after[start..i].trim();
        if tok.is_empty() {
            return Some(Err(syntax("SELECT INTO requires a target".to_string())));
        }
        match parse_pl_target(tok) {
            Ok(x) => targets.push(x),
            Err(e) => return Some(Err(e)),
        }
        let mut j = i;
        while j < after.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < after.len() && bytes[j] == b',' {
            i = j + 1;
            continue;
        }
        i = j;
        break;
    }
    let tail = after[i..].trim();
    let query_text = if tail.is_empty() {
        before.to_string()
    } else {
        format!("{} {}", before, tail)
    };
    let query = match parse_statement(&query_text) {
        Ok(q) => q,
        Err(e) => {
            return Some(Err(SqlError {
                message: format!("syntax error in SELECT INTO query: {}", e.message),
                code: "42601",
            }));
        }
    };
    if !matches!(query, Stmt::Select(_)) {
        return Some(Err(syntax("SELECT INTO query is not a SELECT".to_string())));
    }
    Some(Ok(PlpgsqlStmt::SelectInto {
        targets,
        query: Box::new(query),
        strict,
    }))
}

/// v2.11: parse a DML statement text (INSERT / UPDATE / DELETE /
/// MERGE, plain or WITH-prefixed), extracting a trailing
/// `RETURNING ... INTO <targets>` clause when present. Returns None
/// when the text is not DML.
pub(crate) fn parse_plpgsql_dml(t: &str) -> Result<Option<PlpgsqlStmt>, SqlError> {
    let (core, targets, strict_flag) = if let Some(rp) = plpgsql_top_level_kw(t, "returning") {
        match plpgsql_top_level_kw(&t[rp..], "into") {
            Some(rel) => {
                let ip = rp + rel;
                let mut after = t[ip + 4..].trim();
                let mut strict = false;
                if plpgsql_starts_with_kw(after, "strict") {
                    strict = true;
                    after = plpgsql_strip_kw(after, "strict").unwrap_or("").trim();
                }
                let mut ts = Vec::new();
                for part in split_top_level_commas(after) {
                    ts.push(parse_pl_target(part)?);
                }
                (t[..ip].trim().to_string(), Some(ts), strict)
            }
            None => (t.to_string(), None, false),
        }
    } else {
        (t.to_string(), None, false)
    };
    let stmt = parse_statement(&core).map_err(|e| SqlError {
        message: format!("syntax error in plpgsql statement: {}", e.message),
        code: "42601",
    })?;
    match stmt {
        Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. } | Stmt::Merge { .. } => {
            Ok(Some(PlpgsqlStmt::Dml {
                stmt: Box::new(stmt),
                targets,
                strict: strict_flag,
            }))
        }
        _ => Ok(None),
    }
}

/// v2.11: parse an EXECUTE statement (the EXECUTE keyword already
/// stripped): `<expr> [INTO [STRICT] <targets>] [USING <expr>, ...]`
/// or `<expr> [USING ...]`.
pub(crate) fn parse_plpgsql_execute(rest: &str) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let rest = rest.trim().trim_end_matches(';').trim();
    let into_pos = plpgsql_top_level_kw(rest, "into");
    let using_pos = plpgsql_top_level_kw(rest, "using");
    let first = [into_pos, using_pos].into_iter().flatten().min();
    let expr_text = match first {
        Some(p) => rest[..p].trim(),
        None => rest,
    };
    let expr = parse_statement(&format!("SELECT {}", expr_text)).map_err(|_| {
        syntax(format!(
            "unsupported EXECUTE form: {}",
            rest.chars().take(60).collect::<String>()
        ))
    })?;
    if !matches!(expr, Stmt::Select(_)) {
        return Err(syntax(
            "EXECUTE expression is not an expression".to_string(),
        ));
    }
    let mut targets: Option<Vec<PlTarget>> = None;
    let mut strict = false;
    // v2.45: PG19's grammar allows INTO and USING in either order
    // (pl_gram.y execstmt_execute: the INTO target list ends where
    // USING begins and vice versa). Segment each clause by the
    // other clause's keyword position.
    if let Some(ip) = into_pos {
        let seg_end = match using_pos {
            Some(up) if up > ip => up,
            _ => rest.len(),
        };
        let after = rest[ip + 4..seg_end].trim();
        let after = if plpgsql_starts_with_kw(after, "strict") {
            strict = true;
            plpgsql_strip_kw(after, "strict").unwrap_or("").trim()
        } else {
            after
        };
        let mut ts = Vec::new();
        for part in split_top_level_commas(after) {
            ts.push(parse_pl_target(part)?);
        }
        targets = Some(ts);
    }
    let mut using: Vec<Stmt> = Vec::new();
    if let Some(up) = using_pos {
        let seg_end = match into_pos {
            Some(ip) if ip > up => ip,
            _ => rest.len(),
        };
        let list = rest[up + 5..seg_end].trim();
        for part in split_top_level_commas(list) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let st = parse_statement(&format!("SELECT {}", part)).map_err(|e| SqlError {
                message: format!("syntax error in EXECUTE USING: {}", e.message),
                code: "42601",
            })?;
            if !matches!(st, Stmt::Select(_)) {
                return Err(syntax(
                    "EXECUTE USING item did not parse as an expression".to_string(),
                ));
            }
            using.push(st);
        }
    }
    Ok(PlpgsqlStmt::ExecuteInto {
        expr: Box::new(expr),
        targets,
        strict,
        using,
    })
}

/// v2.12: strip `--` line comments and `/* */` block comments
/// everywhere in a plpgsql fragment (outside string literals).
/// Used on OPEN / FOR argument lists, where the suite keeps a line
/// comment inside the parentheses.
pub(crate) fn plpgsql_strip_all_comments(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                out.push('\'');
                i += 1;
                while i < b.len() {
                    out.push(b[i] as char);
                    if b[i] == b'\'' {
                        if i + 1 < b.len() && b[i + 1] == b'\'' {
                            out.push('\'');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                out.push(' ');
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                out.push(' ');
            }
            c => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}

/// v2.12: parse a cursor argument list (the inside of the parens of
/// `OPEN c(...)` / `FOR r IN c(...)`): a comma list of expressions,
/// each optionally named (`name := expr` or `name => expr`, PG19
/// pl_gram.y cursor argument forms). Values are stored as
/// `SELECT <expr>` statements.
pub(crate) fn parse_plpgsql_cursor_args(
    inside: &str,
) -> Result<Vec<(Option<String>, Stmt)>, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let cleaned = plpgsql_strip_all_comments(inside);
    let mut out = Vec::new();
    if cleaned.trim().is_empty() {
        return Ok(out);
    }
    for part in split_top_level_commas(&cleaned) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        // Named form: an identifier followed by := or =>.
        let mut named: Option<(String, &str)> = None;
        if let Some((id, tail)) = split_ident(part) {
            let tail = tail.trim_start();
            if let Some(x) = tail.strip_prefix(":=") {
                named = Some((id, x.trim()));
            } else if let Some(x) = tail.strip_prefix("=>") {
                named = Some((id, x.trim()));
            }
        }
        let (name, expr_text) = match named {
            Some((n, x)) => (Some(n), x),
            None => (None, part),
        };
        let stmt = parse_statement(&format!("SELECT {}", expr_text)).map_err(|e| SqlError {
            message: format!("syntax error in cursor argument: {}", e.message),
            code: "42601",
        })?;
        if !matches!(stmt, Stmt::Select(_)) {
            return Err(syntax(
                "cursor argument did not parse as an expression".to_string(),
            ));
        }
        out.push((name, stmt));
    }
    Ok(out)
}

/// v2.12: parse an OPEN statement (the OPEN keyword already stripped):
/// `OPEN <var>`, `OPEN <var>(args)`, and
/// `OPEN <var> [[NO] SCROLL] FOR <query | EXECUTE ...>`.
pub(crate) fn parse_plpgsql_open(rest: &str) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let rest = rest.trim().trim_end_matches(';').trim();
    let (var, r) =
        split_ident(rest).ok_or_else(|| syntax("OPEN requires a cursor variable".to_string()))?;
    let mut r = r.trim().to_string();
    // Bound cursor with an argument list.
    if r.starts_with('(') {
        let close =
            plpgsql_matching_paren(&r).ok_or_else(|| syntax("unbalanced OPEN arguments".into()))?;
        let args = parse_plpgsql_cursor_args(&r[1..close])?;
        if !r[close + 1..].trim().is_empty() {
            return Err(syntax("junk after OPEN argument list".to_string()));
        }
        return Ok(PlpgsqlStmt::OpenBound { var, args });
    }
    // Optional [NO] SCROLL. v2.45: unspecified is planner-decided
    // in PG19 and materialized portals here can scan backward, so
    // the default is scrollable; only NO SCROLL forbids it.
    let mut scroll = true;
    if plpgsql_starts_with_kw(&r, "scroll") {
        scroll = true;
        r = plpgsql_strip_kw(&r, "scroll")
            .unwrap_or("")
            .trim()
            .to_string();
    } else if plpgsql_starts_with_kw(&r, "no") {
        let after = plpgsql_strip_kw(&r, "no").unwrap_or("").trim_start();
        if plpgsql_starts_with_kw(after, "scroll") {
            scroll = false;
            r = plpgsql_strip_kw(after, "scroll")
                .unwrap_or("")
                .trim()
                .to_string();
        }
    }
    if r.is_empty() {
        return Ok(PlpgsqlStmt::OpenBound {
            var,
            args: Vec::new(),
        });
    }
    let r2 = plpgsql_strip_kw(&r, "for")
        .ok_or_else(|| syntax(format!("unsupported OPEN form: {}", r)))?;
    let r2 = r2.trim();
    if let Some(e) = plpgsql_strip_kw(r2, "execute") {
        let e = e.trim();
        // Split an optional USING list (top-level keyword).
        let (expr_text, using) = match plpgsql_top_level_kw(e, "using") {
            Some(up) => {
                let mut using = Vec::new();
                for part in split_top_level_commas(e[up + 5..].trim()) {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    let st =
                        parse_statement(&format!("SELECT {}", part)).map_err(|er| SqlError {
                            message: format!("syntax error in OPEN ... USING: {}", er.message),
                            code: "42601",
                        })?;
                    if !matches!(st, Stmt::Select(_)) {
                        return Err(syntax("OPEN USING item is not an expression".into()));
                    }
                    using.push(st);
                }
                (e[..up].trim(), using)
            }
            None => (e, Vec::new()),
        };
        let st = parse_statement(&format!("SELECT {}", expr_text)).map_err(|er| SqlError {
            message: format!("syntax error in OPEN FOR EXECUTE: {}", er.message),
            code: "42601",
        })?;
        if !matches!(st, Stmt::Select(_)) {
            return Err(syntax("OPEN FOR EXECUTE is not an expression".into()));
        }
        return Ok(PlpgsqlStmt::OpenFor {
            var,
            scroll,
            query: None,
            dynamic: Some(Box::new(st)),
            using,
        });
    }
    let query = parse_statement(r2).map_err(|e| SqlError {
        message: format!("syntax error in OPEN FOR query: {}", e.message),
        code: "42601",
    })?;
    if !matches!(query, Stmt::Select(_)) {
        return Err(syntax("OPEN FOR query is not a SELECT".to_string()));
    }
    Ok(PlpgsqlStmt::OpenFor {
        var,
        scroll,
        query: Some(Box::new(query)),
        dynamic: None,
        using: Vec::new(),
    })
}

/// v2.12: parse a FETCH or MOVE statement (keyword already stripped):
/// `[direction] [FROM|IN] <var> [INTO <targets>]`. Directions mirror
/// the SQL grammar (parser.rs parse_fetch_dir) except counts are
/// arbitrary expressions, evaluated at run time.
pub(crate) fn parse_plpgsql_fetch(rest: &str, is_move: bool) -> Result<PlpgsqlStmt, SqlError> {
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let rest = rest.trim().trim_end_matches(';').trim();
    let mut r = rest.to_string();
    let mut dir = PlFetchDir::Forward;
    let mut count: Option<Box<Stmt>> = None;
    // Direction keywords.
    let mut need_count = false;
    if plpgsql_starts_with_kw(&r, "next") {
        r = plpgsql_strip_kw(&r, "next")
            .unwrap_or("")
            .trim()
            .to_string();
    } else if plpgsql_starts_with_kw(&r, "prior") {
        dir = PlFetchDir::Backward;
        r = plpgsql_strip_kw(&r, "prior")
            .unwrap_or("")
            .trim()
            .to_string();
    } else if plpgsql_starts_with_kw(&r, "first") {
        dir = PlFetchDir::First;
        r = plpgsql_strip_kw(&r, "first")
            .unwrap_or("")
            .trim()
            .to_string();
    } else if plpgsql_starts_with_kw(&r, "last") {
        dir = PlFetchDir::Last;
        r = plpgsql_strip_kw(&r, "last")
            .unwrap_or("")
            .trim()
            .to_string();
    } else if plpgsql_starts_with_kw(&r, "forward") || plpgsql_starts_with_kw(&r, "backward") {
        let back = plpgsql_starts_with_kw(&r, "backward");
        dir = if back {
            PlFetchDir::Backward
        } else {
            PlFetchDir::Forward
        };
        r = plpgsql_strip_kw(&r, if back { "backward" } else { "forward" })
            .unwrap_or("")
            .trim()
            .to_string();
        need_count = true; // optional count
    } else if plpgsql_starts_with_kw(&r, "absolute") || plpgsql_starts_with_kw(&r, "relative") {
        let abs = plpgsql_starts_with_kw(&r, "absolute");
        dir = if abs {
            PlFetchDir::Absolute
        } else {
            PlFetchDir::Relative
        };
        r = plpgsql_strip_kw(&r, if abs { "absolute" } else { "relative" })
            .unwrap_or("")
            .trim()
            .to_string();
        need_count = true; // required count
    }
    if need_count {
        // The count expression runs up to the FROM/IN keyword that
        // introduces the cursor name (or, without one, it is the
        // first top-level token sequence before the cursor name —
        // the tests always write FROM/IN with a count, so the
        // fallback splits at the last whitespace before INTO/end is
        // not attempted; a bare ident tail means no count was given).
        let sep = ["from", "in"]
            .iter()
            .filter_map(|kw| plpgsql_top_level_kw(&r, kw))
            .min();
        match sep {
            Some(p) => {
                let ctext = r[..p].trim();
                if ctext.eq_ignore_ascii_case("all") {
                    dir = match dir {
                        PlFetchDir::Forward => PlFetchDir::ForwardAll,
                        PlFetchDir::Backward => PlFetchDir::BackwardAll,
                        d => d,
                    };
                } else if !ctext.is_empty() {
                    let st =
                        parse_statement(&format!("SELECT {}", ctext)).map_err(|e| SqlError {
                            message: format!("syntax error in FETCH count: {}", e.message),
                            code: "42601",
                        })?;
                    if !matches!(st, Stmt::Select(_)) {
                        return Err(syntax("FETCH count is not an expression".into()));
                    }
                    count = Some(Box::new(st));
                }
                r = r[p..].trim().to_string();
            }
            None => {
                // No FROM/IN: only legal when no count was written
                // (FORWARD/BACKWARD bare); ABSOLUTE/RELATIVE require
                // a count, which then is the whole remainder before
                // the cursor name — not separable, so reject.
                if matches!(dir, PlFetchDir::Absolute | PlFetchDir::Relative) {
                    return Err(syntax(
                        "FETCH ABSOLUTE/RELATIVE requires a count and a cursor".into(),
                    ));
                }
            }
        }
    }
    // Optional FROM / IN.
    if plpgsql_starts_with_kw(&r, "from") {
        r = plpgsql_strip_kw(&r, "from")
            .unwrap_or("")
            .trim()
            .to_string();
    } else if plpgsql_starts_with_kw(&r, "in") {
        r = plpgsql_strip_kw(&r, "in").unwrap_or("").trim().to_string();
    }
    let (var, tail) =
        split_ident(&r).ok_or_else(|| syntax("FETCH requires a cursor variable".to_string()))?;
    let tail = tail.trim();
    if is_move {
        if !tail.is_empty() {
            return Err(syntax(format!("junk after MOVE cursor: {}", tail)));
        }
        return Ok(PlpgsqlStmt::Move { var, dir, count });
    }
    let targets = if tail.is_empty() {
        None
    } else {
        let t = plpgsql_strip_kw(tail, "into")
            .ok_or_else(|| syntax(format!("junk after FETCH cursor: {}", tail)))?;
        let mut ts = Vec::new();
        for part in split_top_level_commas(t.trim()) {
            ts.push(parse_pl_target(part)?);
        }
        Some(ts)
    };
    Ok(PlpgsqlStmt::Fetch {
        var,
        dir,
        count,
        targets,
    })
}

/// v1.01/v2.11: parse one single-chunk statement of a plpgsql body.
/// Compound statements (IF / FOR / WHILE / LOOP / CASE / blocks) are
/// assembled by `parse_plpgsql_stmt_list` before this is called.
pub(crate) fn parse_plpgsql_stmt(text: &str) -> Result<PlpgsqlStmt, SqlError> {
    fn unsupported(text: &str) -> SqlError {
        SqlError {
            message: format!(
                "unsupported statement in plpgsql body (only RETURN, RETURN NEXT, RETURN QUERY, :=, FOR..LOOP, IF, CASE, WHILE, LOOP, RAISE, SELECT INTO, DML, EXECUTE, PERFORM, GET DIAGNOSTICS, EXIT, CONTINUE, and ANALYZE are supported): {}",
                text.chars().take(60).collect::<String>()
            ),
            code: "0A000",
        }
    }
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let t = plpgsql_strip_comments(text).trim();
    if t.is_empty() {
        return Err(syntax("empty statement".to_string()));
    }
    // RETURN family. A variable literally named `return` assigned
    // with := / = is an assignment, not a RETURN (PG treats `return`
    // as an unreserved keyword here).
    if let Some(rest) = plpgsql_strip_kw(t, "return") {
        let r = rest.trim_start();
        if r.starts_with(":=") || (r.starts_with('=') && !r.starts_with("==")) {
            // fall through to the assignment path below
        } else if r.is_empty() || r == ";" {
            return Ok(PlpgsqlStmt::ReturnBare);
        } else if let Some(after) = plpgsql_strip_kw(r, "next") {
            if after.trim().is_empty() {
                // v2.12: bare RETURN NEXT — legal for OUT-parameter /
                // RETURNS TABLE functions; placement is validated in
                // plpgsql_validate_returns (which knows the shape).
                return Ok(PlpgsqlStmt::ReturnNextBare);
            }
            return parse_plpgsql_return_next(after);
        } else if let Some(after) = plpgsql_strip_kw(r, "query") {
            let q = after.trim();
            if let Some(e) = plpgsql_strip_kw(q, "execute") {
                let e = e.trim();
                // v2.12: optional USING list binds $1.. in the
                // dynamic command (return_dquery family).
                let (expr_text, using) = match plpgsql_top_level_kw(e, "using") {
                    Some(up) => {
                        let mut using = Vec::new();
                        for part in split_top_level_commas(e[up + 5..].trim()) {
                            let part = part.trim();
                            if part.is_empty() {
                                continue;
                            }
                            let st = parse_statement(&format!("SELECT {}", part))
                                .map_err(|_| unsupported(t))?;
                            match st {
                                Stmt::Select(_) => using.push(st),
                                _ => return Err(unsupported(t)),
                            }
                        }
                        (e[..up].trim(), using)
                    }
                    None => (e, Vec::new()),
                };
                let st = parse_statement(&format!("SELECT {}", expr_text))
                    .map_err(|_| unsupported(t))?;
                return match st {
                    Stmt::Select(_) => Ok(PlpgsqlStmt::ReturnQueryExecute {
                        expr: Box::new(st),
                        using,
                    }),
                    _ => Err(unsupported(t)),
                };
            }
            let st = parse_statement(q).map_err(|_| unsupported(t))?;
            return match st {
                Stmt::Select(_) => Ok(PlpgsqlStmt::ReturnQuery(Box::new(st))),
                // v2.45: `RETURN QUERY SELECT ... INTO t` parses
                // (PG19 plans it as a SELECT INTO); the executor
                // raises SPI's must-return-tuples error at run time.
                Stmt::CreateTableAs { .. } => Ok(PlpgsqlStmt::ReturnQuery(Box::new(st))),
                _ => Err(unsupported(t)),
            };
        } else {
            return parse_plpgsql_return(rest);
        }
    }
    // RAISE (all forms; bare RAISE is Reraise).
    if let Some(rest) = plpgsql_strip_kw(t, "raise") {
        return parse_plpgsql_raise(rest);
    }
    // EXECUTE dynamic SQL.
    if let Some(rest) = plpgsql_strip_kw(t, "execute") {
        return parse_plpgsql_execute(rest);
    }
    // v2.12: cursor statements (OPEN / FETCH / MOVE / CLOSE).
    if let Some(rest) = plpgsql_strip_kw(t, "open") {
        return parse_plpgsql_open(rest);
    }
    if let Some(rest) = plpgsql_strip_kw(t, "fetch") {
        return parse_plpgsql_fetch(rest, false);
    }
    if let Some(rest) = plpgsql_strip_kw(t, "move") {
        return parse_plpgsql_fetch(rest, true);
    }
    if let Some(rest) = plpgsql_strip_kw(t, "close") {
        let rest = rest.trim().trim_end_matches(';').trim();
        let (var, tail) = split_ident(rest)
            .ok_or_else(|| syntax("CLOSE requires a cursor variable".to_string()))?;
        if !tail.trim().is_empty() {
            return Err(syntax(format!("junk after CLOSE cursor: {}", tail)));
        }
        return Ok(PlpgsqlStmt::Close { var });
    }
    // PERFORM: a full query, or an expression.
    if let Some(rest) = plpgsql_strip_kw(t, "perform") {
        let rest = rest.trim().trim_end_matches(';').trim();
        let query_form = plpgsql_starts_with_kw(rest, "select")
            || plpgsql_starts_with_kw(rest, "with")
            || plpgsql_starts_with_kw(rest, "values")
            || plpgsql_starts_with_kw(rest, "table")
            || rest.starts_with('*');
        if query_form {
            let qtext = if let Some(x) = rest.strip_prefix('*') {
                format!("SELECT *{}", x)
            } else {
                rest.to_string()
            };
            if let Ok(st) = parse_statement(&qtext) {
                if matches!(st, Stmt::Select(_)) {
                    return Ok(PlpgsqlStmt::PerformQuery(Box::new(st)));
                }
            }
        }
        let sel = parse_statement(&format!("SELECT {}", rest)).map_err(|_| unsupported(t))?;
        return match sel {
            Stmt::Select(_) => Ok(PlpgsqlStmt::Perform(sel)),
            _ => Err(unsupported(t)),
        };
    }
    // ASSERT <cond> [, <message>].
    if let Some(rest) = plpgsql_strip_kw(t, "assert") {
        let rest = rest.trim().trim_end_matches(';').trim();
        let (cond_text, msg_text) = match plpgsql_top_level_comma(rest) {
            Some(i) => (&rest[..i], Some(rest[i + 1..].trim())),
            None => (rest, None),
        };
        let cond = parse_statement(&format!("SELECT {}", cond_text)).map_err(|_| unsupported(t))?;
        let message = match msg_text {
            Some(m) => {
                let s = parse_statement(&format!("SELECT {}", m)).map_err(|_| unsupported(t))?;
                match s {
                    Stmt::Select(_) => Some(s),
                    _ => return Err(unsupported(t)),
                }
            }
            None => None,
        };
        return match cond {
            Stmt::Select(_) => Ok(PlpgsqlStmt::Assert { cond, message }),
            _ => Err(unsupported(t)),
        };
    }
    // GET [STACKED] DIAGNOSTICS.
    if plpgsql_starts_with_kw(t, "get") {
        let rest = plpgsql_strip_kw(t, "get").unwrap_or("").trim_start();
        let (rest, stacked) = match plpgsql_strip_kw(rest, "stacked") {
            Some(r) => (r.trim_start(), true),
            None => (rest, false),
        };
        let rest = plpgsql_strip_kw(rest, "diagnostics").ok_or_else(|| unsupported(t))?;
        let mut assigns = Vec::new();
        for part in split_top_level_commas(rest.trim()) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (pos, oplen) = plpgsql_find_assign_op(part)
                .ok_or_else(|| syntax(format!("bad GET DIAGNOSTICS item: {}", part)))?;
            let target = parse_pl_target(part[..pos].trim())?;
            let item_text = part[pos + oplen..].trim();
            let (item, _) = split_ident(item_text)
                .ok_or_else(|| syntax(format!("bad GET DIAGNOSTICS item: {}", part)))?;
            assigns.push((target, item.to_ascii_lowercase()));
        }
        if assigns.is_empty() {
            return Err(syntax("GET DIAGNOSTICS without assignments".to_string()));
        }
        return Ok(PlpgsqlStmt::GetDiagnostics { stacked, assigns });
    }
    // EXIT / CONTINUE [label] [WHEN <cond>].
    for (kw, is_exit) in [("exit", true), ("continue", false)] {
        if let Some(rest) = plpgsql_strip_kw(t, kw) {
            let mut r = rest.trim();
            // Optional label: a leading identifier that is not WHEN.
            if !r.is_empty() && !plpgsql_starts_with_kw(r, "when") {
                if let Some((_, tail)) = split_ident(r) {
                    r = tail.trim();
                }
            }
            let when = if r.is_empty() {
                None
            } else if let Some(c) = plpgsql_strip_kw(r, "when") {
                Some(Box::new(parse_plpgsql_cond(c)?))
            } else {
                return Err(unsupported(t));
            };
            return Ok(if is_exit {
                PlpgsqlStmt::Exit { when }
            } else {
                PlpgsqlStmt::Continue { when }
            });
        }
    }
    // SELECT ... INTO / bare SELECT / WITH ... SELECT INTO.
    if plpgsql_starts_with_kw(t, "select") || plpgsql_starts_with_kw(t, "with") {
        if let Some(r) = parse_plpgsql_select_into(t) {
            return r;
        }
        // No INTO: a WITH-prefixed DML, or a bare SELECT (which PG
        // executes and then errors 42601 "query has no destination";
        // model it as a SELECT INTO with no targets).
        if let Some(d) = parse_plpgsql_dml(t)? {
            return Ok(d);
        }
        let st = parse_statement(t).map_err(|_| unsupported(t))?;
        return match st {
            Stmt::Select(_) => Ok(PlpgsqlStmt::SelectInto {
                targets: Vec::new(),
                query: Box::new(st),
                strict: false,
            }),
            _ => Err(unsupported(t)),
        };
    }
    // Bare DML.
    if plpgsql_starts_with_kw(t, "insert")
        || plpgsql_starts_with_kw(t, "update")
        || plpgsql_starts_with_kw(t, "delete")
        || plpgsql_starts_with_kw(t, "merge")
    {
        if let Some(d) = parse_plpgsql_dml(t)? {
            return Ok(d);
        }
        return Err(unsupported(t));
    }
    // v2.45: subscript assignment `var[...] := expr` /
    // `rec.field[...] := expr` (plpgsql_try_assign declines the
    // bracket form).
    if let Some(r) = parse_plpgsql_subscript_assign(t) {
        return r;
    }
    // Assignment: `target := expr` / `target = expr`.
    if let Some((target, rhs)) = plpgsql_try_assign(t) {
        // A statement keyword can never be an assignment target; the
        // dispatch above has already claimed those, except utility
        // starters (analyze/grant/...), whose next token is never an
        // assignment operator, so this is safe.
        let stmt = parse_statement(&format!("SELECT {}", rhs)).map_err(|e| SqlError {
            message: format!("syntax error in assignment expression: {}", e.message),
            code: "42601",
        })?;
        if !matches!(stmt, Stmt::Select(_)) {
            return Err(syntax(
                "assignment expression did not parse as SELECT".to_string(),
            ));
        }
        return Ok(match target {
            PlTarget::Var(var) => PlpgsqlStmt::Assign { var, select: stmt },
            PlTarget::Field(var, field) => PlpgsqlStmt::AssignField {
                var,
                field,
                select: stmt,
            },
            PlTarget::Param(index) => PlpgsqlStmt::AssignParam {
                index,
                select: stmt,
            },
        });
    }
    // Utility statements (ANALYZE, GRANT/REVOKE forms).
    let stmt = parse_statement(t).map_err(|_| unsupported(t))?;
    match stmt {
        Stmt::Analyze { .. } => Ok(PlpgsqlStmt::Utility(stmt)),
        Stmt::Grant { .. }
        | Stmt::Revoke { .. }
        | Stmt::GrantRole { .. }
        | Stmt::RevokeRole { .. } => Ok(PlpgsqlStmt::Utility(stmt)),
        // v2.45: COMMENT ON inside a body (PG19 executes utility
        // statements via SPI; the unreserved-keyword test pins a
        // COMMENT ON FUNCTION in a body whose variable is also
        // named `comment`).
        Stmt::CommentOn { .. }
        | Stmt::CommentOnTrigger { .. }
        | Stmt::CommentOnConstraint { .. } => Ok(PlpgsqlStmt::Utility(stmt)),
        _ => Err(unsupported(t)),
    }
}

/// v1.96: byte index of the first comma at paren depth 0 outside
/// string literals (ASSERT's condition/message split).
pub(crate) fn plpgsql_top_level_comma(text: &str) -> Option<usize> {
    let b = text.as_bytes();
    let mut i = 0;
    let mut depth = 0i32;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\'' {
                        if i + 1 < b.len() && b[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
            }
            b',' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// v1.01: parse one WHEN condition (`name` or `SQLSTATE 'code'`,
/// PG19 pl_gram.y `proc_condition`). Returns the condition's SQLSTATEs
/// and the unconsumed remainder.
pub(crate) fn parse_plpgsql_condition(p: &str) -> Result<(Vec<String>, &str), SqlError> {
    let p = p.trim_start();
    if let Some(after) = plpgsql_strip_kw(p, "sqlstate") {
        let lit = after.trim_start();
        let rest = lit.strip_prefix('\'').ok_or_else(|| SqlError {
            message: "SQLSTATE condition requires a string literal".to_string(),
            code: "42601",
        })?;
        let end = rest.find('\'').ok_or_else(|| SqlError {
            message: "SQLSTATE condition requires a string literal".to_string(),
            code: "42601",
        })?;
        let code = &rest[..end];
        // PG validates: exactly 5 chars of 0-9A-Z (pl_gram.y).
        if code.len() != 5
            || !code
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
        {
            return Err(SqlError {
                message: "invalid SQLSTATE code".to_string(),
                code: "42601",
            });
        }
        return Ok((vec![code.to_string()], &rest[end + 1..]));
    }
    let mut id_len = 0;
    for (i, c) in p.char_indices() {
        if c.is_alphanumeric() || c == '_' {
            id_len = i + c.len_utf8();
        } else {
            break;
        }
    }
    if id_len == 0 {
        return Err(SqlError {
            message: "syntax error in WHEN condition".to_string(),
            code: "42601",
        });
    }
    let (name, restp) = p.split_at(id_len);
    Ok((plpgsql_condition_named(name)?, restp))
}

/// v1.01: append an implicit `RETURN NULL` unless the statement list
/// already ends with RETURN (PG19 `add_dummy_return`, `pl_comp.c`).
pub(crate) fn plpgsql_ensure_trailing_return(stmts: &mut Vec<PlpgsqlStmt>) -> Result<(), SqlError> {
    let needs = !matches!(stmts.last(), Some(PlpgsqlStmt::Return(_)));
    if needs {
        let null_sel = parse_statement("SELECT NULL").map_err(|e| SqlError {
            message: format!("internal error building implicit RETURN: {}", e.message),
            code: "XX000",
        })?;
        stmts.push(PlpgsqlStmt::Return(null_sel));
    }
    Ok(())
}

/// v1.01/v2.11: parse a PL/pgSQL body:
/// `[<<label>>] [DECLARE <decls>] BEGIN <stmts> [EXCEPTION
/// <handlers>] END [label]` (PG19 pl_gram.y `pl_block`).
///
/// v2.11 restructures the parse around `parse_plpgsql_block_contents`
/// + `parse_plpgsql_stmt_list`, so the full statement grammar (IF /
/// SELECT INTO / DML / nested blocks / loops) is available at every
/// nesting level, not just a bounded top-level subset.
pub fn parse_plpgsql_body(
    body: &str,
    returns_set: bool,
    is_void: bool,
    has_out: bool,
    arg_names: &[String],
) -> Result<PlpgsqlBody, SqlError> {
    let unsupported = |msg: String| SqlError {
        message: msg,
        code: "0A000",
    };
    let syntax = |msg: String| SqlError {
        message: msg,
        code: "42601",
    };
    let mut text = plpgsql_strip_comments(body).trim().to_string();
    // v2.45: leading option lines (PG19 pl_comp.c reads them from
    // the start of the body): `#variable_conflict <mode>` and
    // `#print_strict_params <on|off>`, one per line.
    let mut variable_conflict: Option<String> = None;
    let mut print_strict_params: Option<bool> = None;
    while text.starts_with('#') {
        let (line, rest) = match text.find('\n') {
            Some(p) => (
                text[..p].trim().to_string(),
                text[p + 1..].trim().to_string(),
            ),
            None => (text.clone(), String::new()),
        };
        let mut words = line[1..].split_whitespace();
        match (words.next(), words.next()) {
            (Some("variable_conflict"), Some(mode))
                if matches!(mode, "error" | "use_variable" | "use_column") =>
            {
                variable_conflict = Some(mode.to_string());
            }
            (Some("print_strict_params"), Some(v)) => {
                print_strict_params = Some(matches!(v, "on" | "true" | "yes" | "1"));
            }
            _ => {
                return Err(syntax(format!(
                    "unrecognized plpgsql option line: {}",
                    line.chars().take(40).collect::<String>()
                )));
            }
        }
        text = rest;
    }
    // Optional block label `<<name>>`.
    let mut label: Option<String> = None;
    if text.starts_with("<<") {
        let close = text
            .find(">>")
            .ok_or_else(|| syntax("unterminated block label".to_string()))?;
        let name = text[2..close].trim().to_lowercase();
        if name.is_empty() {
            return Err(syntax("empty block label".to_string()));
        }
        label = Some(name);
        text = text[close + 2..].trim().to_string();
    }
    // Optional DECLARE section before BEGIN.
    let mut decls: Vec<PlpgsqlDecl> = Vec::new();
    let mut code = text;
    if plpgsql_starts_with_kw(&code, "declare") {
        let after = plpgsql_strip_kw(&code, "declare").unwrap_or("");
        let bp = plpgsql_top_level_kw(after, "begin")
            .ok_or_else(|| syntax("DECLARE section without BEGIN".to_string()))?;
        decls = parse_plpgsql_decls(after[..bp].trim())?;
        code = after[bp..].trim().to_string();
    }
    if !plpgsql_starts_with_kw(&code, "begin") {
        return Err(unsupported(format!(
            "plpgsql body must start with BEGIN, got: {}",
            code.chars().take(40).collect::<String>()
        )));
    }
    let after_begin = plpgsql_strip_kw(&code, "begin").unwrap_or("");
    let inner = plpgsql_strip_outer_end(after_begin, label.as_deref())?;
    let (mut stmts, mut handlers) = parse_plpgsql_block_contents(inner, &mut decls)?;
    // v2.11: the implicit FOUND variable (PG19: a function-local
    // bool, initially false). Appended last so user declaration
    // indices never shift; skipped when the user declared the name.
    if !decls.iter().any(|d| d.name == "found") {
        decls.push(PlpgsqlDecl {
            name: "found".to_string(),
            type_name: "boolean".to_string(),
            default: None,
            alias_for: None,
            is_cursor: false,
            implicit: true,
            alias_slot: None,
            cursor_query: None,
            cursor_params: Vec::new(),
            cursor_scroll: None,
            is_constant: false,
            collation: None,
            not_null: false,
            typmod: None,
        });
    }
    // v2.45: SQLSTATE / SQLERRM — PG19 exposes them as special
    // variables inside EXCEPTION handlers (pl_exec.c copies the
    // current error's code and message text into them when a handler
    // is entered). Modeled as implicit text decls seeded by the
    // executor's handler paths; user declarations of the same names
    // win (the names are not reserved in PG).
    for special in ["sqlstate", "sqlerrm"] {
        if !decls.iter().any(|d| d.name == special) {
            decls.push(PlpgsqlDecl {
                name: special.to_string(),
                type_name: "text".to_string(),
                default: None,
                alias_for: None,
                is_cursor: false,
                implicit: true,
                alias_slot: None,
                cursor_query: None,
                cursor_params: Vec::new(),
                cursor_scroll: None,
                is_constant: false,
                collation: None,
                not_null: false,
                typmod: None,
            });
        }
    }
    plpgsql_validate_returns(&stmts, &handlers, returns_set, is_void, has_out)?;
    // v2.12: name validation also sees the function's argument
    // names (assignment to an OUT/INOUT argument, FETCH into an
    // argument, etc. are legal PG19); stub decls carry the names
    // for validation only — the stored body keeps its own decls,
    // and CREATE/rebuild inject the real alias declarations.
    let mut vdecls = decls.clone();
    for n in arg_names {
        vdecls.push(PlpgsqlDecl {
            name: n.clone(),
            type_name: String::new(),
            default: None,
            alias_for: None,
            is_cursor: false,
            implicit: true,
            alias_slot: None,
            cursor_query: None,
            cursor_params: Vec::new(),
            cursor_scroll: None,
            is_constant: false,
            collation: None,
            not_null: false,
            typmod: None,
        });
    }
    plpgsql_validate_vars(&vdecls, &stmts, &handlers, label.as_deref())?;
    plpgsql_validate_cursor_args(&decls, &stmts, &handlers)?;
    // v1.03: a SETOF function returns its accumulated rows; no dummy
    // RETURN is appended (PG19 `add_dummy_return` only applies to
    // scalar functions).
    let mut trailing_dummy = false;
    if !returns_set {
        trailing_dummy = !matches!(stmts.last(), Some(PlpgsqlStmt::Return(_)));
        plpgsql_ensure_trailing_return(&mut stmts)?;
        for h in &mut handlers {
            plpgsql_ensure_trailing_return(&mut h.stmts)?;
        }
    }
    Ok(PlpgsqlBody {
        decls,
        label,
        variable_conflict,
        print_strict_params,
        conflict_error: None,
        stmts,
        handlers,
        trailing_dummy,
    })
}

/// v2.12: PG19 pl_comp.c's parse-time checks for OPEN / FOR-over-
/// cursor argument lists against the cursor's declared parameters:
/// a parameter supplied twice is `value for parameter "%s" of
/// cursor "%s" specified more than once`; a list that leaves some
/// parameter unsupplied is `not enough arguments for cursor "%s"`
/// (both 42601). Only lists that supply at least one argument are
/// checked (an empty list is the executor's "arguments required"
/// case, matching exec_stmt_open).
pub(crate) fn plpgsql_validate_cursor_args(
    decls: &[PlpgsqlDecl],
    stmts: &[PlpgsqlStmt],
    handlers: &[PlpgsqlHandler],
) -> Result<(), SqlError> {
    fn check(
        decls: &[PlpgsqlDecl],
        cursor: &str,
        args: &[(Option<String>, Stmt)],
    ) -> Result<(), SqlError> {
        if args.is_empty() {
            return Ok(());
        }
        let Some(d) = decls.iter().find(|d| d.name == cursor) else {
            return Ok(());
        };
        if !d.is_cursor || d.cursor_params.is_empty() {
            return Ok(());
        }
        let mut assigned: Vec<Option<String>> = vec![None; d.cursor_params.len()];
        // PG19: a positional argument binds the parameter at its
        // own ordinal position in the list (so `(param2 := 20, 21)`
        // supplies parameter 2 twice — the namedparmcursor_test3
        // case); a named argument binds by name.
        for (pos, (name, _)) in args.iter().enumerate() {
            let idx = match name {
                Some(n) => {
                    let Some(i) = d.cursor_params.iter().position(|(pn, _)| pn == n) else {
                        return Err(SqlError {
                            message: format!(
                                "parameter \"{}\" of cursor \"{}\" does not exist",
                                n, cursor
                            ),
                            code: "42601",
                        });
                    };
                    i
                }
                None => pos,
            };
            if idx >= assigned.len() || assigned[idx].is_some() {
                let pname = d
                    .cursor_params
                    .get(idx)
                    .map(|(n, _)| n.clone())
                    .unwrap_or_default();
                return Err(SqlError {
                    message: format!(
                        "value for parameter \"{}\" of cursor \"{}\" specified more than once",
                        pname, cursor
                    ),
                    code: "42601",
                });
            }
            assigned[idx] = Some(String::new());
        }
        if assigned.iter().any(|a| a.is_none()) {
            return Err(SqlError {
                message: format!("not enough arguments for cursor \"{}\"", cursor),
                code: "42601",
            });
        }
        Ok(())
    }
    fn walk(decls: &[PlpgsqlDecl], stmts: &[PlpgsqlStmt]) -> Result<(), SqlError> {
        for s in stmts {
            match s {
                PlpgsqlStmt::OpenBound { var, args } => check(decls, var, args)?,
                PlpgsqlStmt::ForCursor {
                    cursor, args, body, ..
                } => {
                    // v2.12 finishing (PG19 pl_gram.y FORC): a cursor
                    // FOR loop needs a BOUND cursor variable — one
                    // declared with `CURSOR ... FOR <query>`. A plain
                    // refcursor variable (cursor_query None) is a
                    // CREATE-time error (the forc_bad case). Names
                    // not in `decls` (function arguments) keep the
                    // lenient behavior of `check` below.
                    if let Some(d) = decls.iter().find(|d| d.name == *cursor) {
                        if d.cursor_query.is_none()
                            && (d.is_cursor || d.type_name.eq_ignore_ascii_case("refcursor"))
                        {
                            return Err(SqlError {
                                message: "cursor FOR loop must use a bound cursor variable"
                                    .to_string(),
                                code: "42601",
                            });
                        }
                    }
                    check(decls, cursor, args)?;
                    walk(decls, body)?;
                }
                PlpgsqlStmt::ForQuery { body, .. }
                | PlpgsqlStmt::ForRange { body, .. }
                | PlpgsqlStmt::While { body, .. }
                | PlpgsqlStmt::Loop { body } => walk(decls, body)?,
                PlpgsqlStmt::If {
                    branches,
                    else_body,
                }
                | PlpgsqlStmt::Case {
                    branches,
                    else_body,
                } => {
                    for (_, b) in branches {
                        walk(decls, b)?;
                    }
                    walk(decls, else_body)?;
                }
                PlpgsqlStmt::Block {
                    stmts, handlers, ..
                } => {
                    walk(decls, stmts)?;
                    for h in handlers {
                        walk(decls, &h.stmts)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    walk(decls, stmts)?;
    for h in handlers {
        walk(decls, &h.stmts)?;
    }
    Ok(())
}

/// v1.00: parse a bounded trigger-function body (`RETURNS trigger`,
/// `LANGUAGE plpgsql`) into [`TriggerBodyStmt`]s. The grammar is
/// deliberately small — `BEGIN <stmt>; ... END` where each statement is
/// one of:
/// - `NEW.<col> = <expr>` or `NEW.<col> := <expr>` (assignment)
/// - `RETURN NEW` | `RETURN OLD` | `RETURN NULL`
/// - `RAISE NOTICE '<format>' [, <expr> ...]` |
///   `RAISE EXCEPTION '<format>' [, <expr> ...]`
///
/// Expressions reuse the main SQL expression parser. Anything else is a
/// 42601 syntax error (like PG's plpgsql validator at CREATE time).
pub fn parse_trigger_body(body: &str) -> Result<TriggerBody, SqlError> {
    let tokens = tokenize(body)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        unnamed_seq: 0,
        allow_similar_to: true,
        last_bit_typmod: None,
        last_numeric_typmod: None,
        last_char_typmod: None,
        last_ts_typmod: None,
        select_into: None,
    };
    p.parse_trigger_body_stmts()
}

/// v2.10: a parsed trigger-function body: the optional `DECLARE`
/// section's variables (name + optional default expression; declared
/// types are consumed but not modeled — values are dynamically typed
/// like the rest of the bounded trigger grammar) plus the statement
/// list.
#[derive(Clone, Debug)]
pub struct TriggerBody {
    pub decls: Vec<TriggerDecl>,
    pub stmts: Vec<TriggerBodyStmt>,
}

/// v2.10: one `DECLARE`d variable of a trigger body.
#[derive(Clone, Debug)]
pub struct TriggerDecl {
    pub name: String,
    pub default: Option<Expr>,
    /// v2.10: `name ALIAS FOR NEW|OLD` — the variable names the
    /// trigger's row image (PG19 plpgsql alias declarations).
    pub alias_for: Option<String>,
}

/// v2.10: an IF/ELSIF condition of a trigger body. plpgsql splices
/// the condition text into a SELECT, so a condition may be a plain
/// expression or a query fragment (`count(*) = 0 FROM t WHERE ...`).
#[derive(Clone, Debug)]
pub enum TrigCond {
    Expr(Expr),
    Query(Box<Stmt>),
}

/// v2.10: a `SELECT ... INTO` / DML target in a trigger body.
#[derive(Clone, Debug, PartialEq)]
pub enum TrigIntoTarget {
    /// A DECLAREd variable (or the FOR record variable).
    Var(String),
    /// `NEW.<col>`.
    NewCol(String),
}

/// v2.10: the row source of a `FOR var IN ... LOOP`.
#[derive(Clone, Debug)]
pub enum TrigForSource {
    /// A parsed query statement (`Stmt::Select`).
    Query(Stmt),
    /// `FOR var IN EXECUTE <expr> LOOP` — the expression yields the
    /// query text at run time.
    Dynamic(Expr),
}

/// v0.86: `VOLATILE` / `STABLE` / `IMMUTABLE` markers. Stored for
/// catalog fidelity; the executor does not yet reorder or cache on
/// volatility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuncVolatility {
    Volatile,
    Stable,
    Immutable,
}

/// v0.88: one key column of `CREATE INDEX`. Either a plain column
/// (`name`) or an index expression (`expr`, the source text — stored
/// for catalog fidelity; the v0.88 planner does not evaluate it).
#[derive(Clone, Debug)]
pub struct IndexColSpec {
    pub name: Option<String>,
    pub expr: Option<String>,
    pub desc: bool,
    pub nulls_first: bool,
    /// v1.99: `COLLATE name` on the key (PG19 IndexElem.collation).
    pub collate: Option<String>,
    /// v1.99: operator class on the key, last name component
    /// (PG19 IndexElem.opclass).
    pub opclass: Option<String>,
}

// ---------------------------------------------------------------------------
// v1.00: triggers (PG19 `CreateTrigStmt`, bounded). BEFORE INSERT
// FOR EACH ROW triggers fire in the executor (NEW assignment,
// RETURN NEW/NULL, RAISE NOTICE); AFTER triggers and other events are
// parsed and cataloged but never fired (documented gap).
// ---------------------------------------------------------------------------

/// v1.00: trigger timing (PG19 `TRIGGER_BEFORE` / `TRIGGER_AFTER`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerTiming {
    Before,
    After,
    /// v2.14: INSTEAD OF (views only, FOR EACH ROW only; PG19
    /// `TRIGGER_TYPE_INSTEAD`).
    InsteadOf,
}

/// v1.00: trigger event bitmask (PG19 `TRIGGER_INSERT` etc., simplified
/// to one bit per event so it fits in a single WAL/checkpoint byte).
pub mod trig_event {
    /// INSERT event.
    pub const INSERT: u8 = 1;
    /// DELETE event.
    pub const DELETE: u8 = 2;
    /// UPDATE event.
    pub const UPDATE: u8 = 4;
    /// TRUNCATE event (parsed; never fired in v1.00).
    pub const TRUNCATE: u8 = 8;
}

/// v1.00: a trigger definition as parsed from `CREATE TRIGGER`. Stored
/// on the table's catalog entry (`storage::Table.triggers`) so it
/// versions, WAL-replays, and checkpoints with the table. `args` are
/// the `EXECUTE FUNCTION f(args)` argument source texts (debug format);
/// v1.00 accepts them syntactically but does not pass them to the
/// function (no `TG_ARGV`).
#[derive(Clone, Debug)]
pub struct TriggerDef {
    pub name: String,
    pub timing: TriggerTiming,
    pub events: u8,
    pub for_each_row: bool,
    pub function: String,
    /// v1.00: accepted syntactically, not passed to the function (no
    /// `TG_ARGV`). Kept so the DDL round-trips faithfully.
    #[allow(dead_code)]
    pub args: Vec<String>,
    /// v2.09: `CREATE CONSTRAINT TRIGGER` (PG19 `CreateTrigStmt.
    /// isconstraint`). Constraint triggers are always AFTER / FOR EACH
    /// ROW and may be DEFERRABLE.
    pub is_constraint: bool,
    /// v2.09: DEFERRABLE (constraint triggers only; PG19
    /// `pg_trigger.tgdeferrable`).
    pub deferrable: bool,
    /// v2.09: INITIALLY DEFERRED (PG19 `tginitdeferred`); implies
    /// deferrable when set at parse time (parse_utilcmd rule, applied
    /// in the parser).
    pub initially_deferred: bool,
    /// v2.09: [NOT] ENFORCED on a constraint trigger (default true;
    /// PG19 ConstraintAttributeSpec CAS_ENFORCED). A non-enforced
    /// constraint trigger never fires.
    pub enforced: bool,
    /// v2.09: the `FROM <table>` referenced table of a constraint
    /// trigger (PG19 `tgconstrrelid`); `None` for plain triggers.
    pub constr_rel: Option<String>,
    /// v2.09: the trigger was declared with REFERENCING transition
    /// tables. Transition tables are not materialized (held back),
    /// so such triggers are cataloged but never fired.
    pub has_transition: bool,
    /// v2.09: `UPDATE OF col [, ...]` column list (PG19 `tgattr`);
    /// empty means any column.
    pub update_cols: Vec<String>,
    /// v2.09: the `WHEN (...)` expression, stored (v1.00 parsed but
    /// discarded it) and evaluated per row at fire time with OLD/NEW
    /// in scope. Persisted through the constraints codec.
    pub when_expr: Option<Expr>,
    /// v2.14: REFERENCING OLD TABLE AS <name> (PG19 tgnewtable/
    /// tg_oldtable names). The transition relation is materialized as
    /// a session temp table for the duration of firing.
    pub old_table: Option<String>,
    /// v2.14: REFERENCING NEW TABLE AS <name>.
    pub new_table: Option<String>,
    /// v2.14: ALTER TABLE … {ENABLE|DISABLE} TRIGGER state (PG19
    /// tgenabled): b'O' origin (default), b'A' always, b'R' replica,
    /// b'D' disabled.
    pub tgenabled: u8,
}

impl TriggerDef {
    /// v2.14: does the trigger fire in an origin-mode session?
    /// (PG19: 'O' and 'A' fire; 'R' fires only in replica mode and
    /// 'D' never — this engine's sessions are always origin mode.)
    pub fn fires(&self) -> bool {
        self.tgenabled == b'O' || self.tgenabled == b'A'
    }
}

/// v2.19: rule events (PG19 pg_rewrite.ev_type characters as bytes:
/// '1' SELECT, '2' UPDATE, '3' INSERT, '4' DELETE).
pub mod rule_event {
    pub const SELECT: u8 = b'1';
    pub const UPDATE: u8 = b'2';
    pub const INSERT: u8 = b'3';
    pub const DELETE: u8 = b'4';
    /// PG19 CmdType name for messages ("INSERT" / "UPDATE" / ...).
    pub fn name(ev: u8) -> &'static str {
        match ev {
            SELECT => "SELECT",
            UPDATE => "UPDATE",
            INSERT => "INSERT",
            _ => "DELETE",
        }
    }
}

/// v2.19: one action statement of a CREATE RULE (PG19 RuleStmt
/// actions). The source `text` (token-rendered at parse time) is
/// kept for pg_get_ruledef / pg_rules reconstruction and for
/// checkpoint re-parse; `stmt` is the parsed form executed at fire
/// time (after NEW/OLD substitution).
#[derive(Clone, Debug)]
pub struct RuleAction {
    pub text: String,
    pub stmt: Stmt,
}

/// v2.19: a rewrite rule (PG19 pg_rewrite row). Stored in
/// `Database::rules` keyed by event-relation base name.
#[derive(Clone, Debug)]
pub struct RuleDef {
    pub name: String,
    /// One of `rule_event::*`.
    pub event: u8,
    /// DO INSTEAD (vs DO ALSO, the default).
    pub instead: bool,
    /// DO [INSTEAD] NOTHING: no actions; an INSTEAD NOTHING rule
    /// still suppresses the original action for matching rows.
    pub nothing: bool,
    /// The WHERE qualification (PG19 ev_qual), analyzed against the
    /// event relation with NEW/OLD pseudotables.
    pub condition: Option<Expr>,
    /// Token-rendered condition source (deparse / checkpoint).
    pub condition_text: Option<String>,
    pub actions: Vec<RuleAction>,
    /// PG19 ev_enabled: b'O' origin, b'D' disabled, b'A' always,
    /// b'R' replica (ALTER TABLE ... ENABLE/DISABLE RULE).
    pub enabled: u8,
    /// pg_rewrite.oid (Database::next_oid at CREATE).
    pub oid: u32,
}

impl RuleDef {
    /// PG19 fireRules: in origin/local sessions 'O' and 'A' fire;
    /// in replica sessions 'R' and 'A' fire; 'D' never fires.
    pub fn fires(&self, replica: bool) -> bool {
        if replica {
            self.enabled == b'R' || self.enabled == b'A'
        } else {
            self.enabled == b'O' || self.enabled == b'A'
        }
    }
    /// Does any action carry a RETURNING clause? (PG19: at most one
    /// action may, in an unconditional INSTEAD rule.)
    pub fn action_returning(&self) -> Option<&[SelectItem]> {
        self.actions.iter().find_map(|a| match &a.stmt {
            Stmt::Insert { returning, .. } if !returning.is_empty() => Some(&returning[..]),
            Stmt::Update { returning, .. } if !returning.is_empty() => Some(&returning[..]),
            Stmt::Delete { returning, .. } if !returning.is_empty() => Some(&returning[..]),
            _ => None,
        })
    }
}

/// v1.00: one statement of a bounded trigger-function body
/// (`RETURNS trigger`, `LANGUAGE plpgsql`). This is a separate,
/// deliberately small grammar — not an expansion of the bounded
/// PL/pgSQL function body (`desugar_plpgsql_body`): it supports exactly
/// what BEFORE ROW triggers need.
#[derive(Clone, Debug)]
pub enum TriggerBodyStmt {
    /// `NEW.col = <expr>` or `NEW.col := <expr>`.
    Assign { col: String, expr: Expr },
    /// `RETURN NEW`.
    ReturnNew,
    /// `RETURN OLD`.
    ReturnOld,
    /// `RETURN NULL` — the row is skipped (like PG19).
    ReturnNull,
    /// `RAISE <level> '<format>' [, <expr> ...]`.
    Raise {
        level: RaiseLevel,
        format: String,
        args: Vec<Expr>,
    },
    /// v1.96: `PERFORM <expr>` — evaluate and discard (trigger
    /// bodies are plpgsql; CREATE CONSTRAINT TRIGGER trojan tests
    /// rely on it).
    Perform(Expr),
    /// v2.09: `IF <cond> THEN <body> [ELSIF <cond> THEN <body> ...]
    /// [ELSE <body>] END IF` (PG19 plpgsql PLPGSQL_STMT_IF). Branches
    /// are tried in order; the first true condition's body runs.
    If {
        branches: Vec<(TrigCond, Vec<TriggerBodyStmt>)>,
        else_body: Vec<TriggerBodyStmt>,
    },
    /// v2.10: `RETURN <alias>` where the name is an ALIAS FOR NEW /
    /// OLD declaration (PG allows returning the alias directly).
    ReturnAlias(String),
    /// v2.09: a nested `BEGIN <body> [EXCEPTION WHEN <cond> THEN
    /// <body> ...] END` block (PG19 PLPGSQL_STMT_BLOCK with an
    /// exception section). Handler keys are lowercased condition
    /// names (`division_by_zero`), `sqlstate 'XXYYY'` rendered as
    /// `sqlstate:XXYYY`, or `others`. An error raised inside `body`
    /// whose SQLSTATE matches a handler runs that handler instead of
    /// propagating; the handler's own RETURN ends the function.
    Block {
        body: Vec<TriggerBodyStmt>,
        handlers: Vec<(Vec<String>, Vec<TriggerBodyStmt>)>,
    },
    /// v2.10: `var := <expr>` / `var = <expr>` — assignment to a
    /// DECLAREd variable (PG19 PLPGSQL_STMT_ASSIGN for scalars).
    VarAssign { var: String, expr: Expr },
    /// v2.10: `NEW := <expr>` — whole-row assignment to NEW (PG19
    /// PLPGSQL_STMT_ASSIGN on the NEW record); the expression must
    /// evaluate to a record, whose fields replace NEW's by name.
    AssignNewWhole(Expr),
    /// v2.10: a DML statement (`INSERT` / `UPDATE` / `DELETE`,
    /// including the `WITH ... <dml>` forms) executed through the
    /// statement executor with NEW/OLD/variable binding (PG19
    /// PLPGSQL_STMT_EXECSQL for DML). Sets FOUND from the affected
    /// row count.
    Dml(Stmt),
    /// v2.10: `SELECT ... INTO <targets>` (PG19
    /// PLPGSQL_STMT_EXECSQL with an INTO clause; non-STRICT: no rows
    /// leaves targets NULL and FOUND false, extra rows are ignored
    /// after the first).
    SelectInto {
        targets: Vec<TrigIntoTarget>,
        query: Box<Stmt>,
    },
    /// v2.10: DML with `RETURNING ... INTO <targets>` (PG19
    /// PLPGSQL_STMT_EXECSQL: the INTO clause after RETURNING binds
    /// the first returned row).
    DmlInto {
        targets: Vec<TrigIntoTarget>,
        stmt: Box<Stmt>,
    },
    /// v2.10: `PERFORM <query>` — a SELECT (or WITH...SELECT, or the
    /// `PERFORM FROM ...` shorthand) run for effect, rows discarded,
    /// FOUND set (PG19 PLPGSQL_STMT_PERFORM over an EXECSQL query).
    PerformQuery(Stmt),
    /// v2.10: `EXECUTE <expr>` — dynamic SQL (PG19
    /// PLPGSQL_STMT_DYNEXECUTE without INTO/USING, which stay
    /// unsupported). The expression yields the command text, which is
    /// parsed and executed through the statement executor.
    Execute(Expr),
    /// v2.10: `RAISE EXCEPTION SQLSTATE '<code>'` (PG19
    /// PLPGSQL_STMT_RAISE with a SQLSTATE option and no format
    /// string; the message is empty).
    RaiseSqlstate { code: String },
    /// v2.10: `FOR var IN <low> .. <high> LOOP` (PG19
    /// PLPGSQL_STMT_FORC; `REVERSE` iterates downward).
    ForRange {
        var: String,
        low: Expr,
        high: Expr,
        reverse: bool,
        body: Vec<TriggerBodyStmt>,
    },
    /// v2.10: `FOR var IN <query> LOOP` / `FOR var IN EXECUTE <expr>
    /// LOOP` (PG19 PLPGSQL_STMT_FORS / DYNFORS). The variable binds
    /// each row: `var` reads as the first column, `var.<col>` as the
    /// named column.
    ForQuery {
        var: String,
        source: TrigForSource,
        body: Vec<TriggerBodyStmt>,
    },
}

/// v1.00: `RAISE` levels supported in trigger bodies. v1.96 adds
/// WARNING (a notice-class message, like PG). DEBUG/LOG/INFO stay
/// rejected at parse time with 0A000.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaiseLevel {
    Notice,
    Exception,
    Warning,
}

/// v1.38: `CREATE CAST` coercion method (PG19 `CoercionMethod`).
/// Only `Binary` (`WITHOUT FUNCTION`) is executed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastMethod {
    Binary,
    Function,
    InOut,
}

/// v1.38: `CREATE CAST` coercion context (PG19 `CoercionContext`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastContext {
    Implicit,
    Assignment,
    Explicit,
}

/// v1.45: PG19 EXPLAIN option set, mirroring `ExplainState` fields consumed
/// by `explain_state.c`'s `ParseExplainOptionList`. Only `analyze`/`costs`
/// affect plan output today; every other option is parsed and validated
/// exactly like PG19 (including the options PG19 accepts but we do not
/// render yet) and stored here for future versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplainOpts {
    pub verbose: bool,
    pub buffers: bool,
    pub wal: bool,
    pub timing: bool,
    pub summary: bool,
    pub settings: bool,
    pub memory: bool,
    pub generic_plan: bool,
    pub io: bool,
    pub serialize: ExplainSerialize,
    pub format: ExplainFormat,
}

impl Default for ExplainOpts {
    fn default() -> Self {
        ExplainOpts {
            verbose: false,
            buffers: false,
            wal: false,
            timing: false,
            summary: false,
            settings: false,
            memory: false,
            generic_plan: false,
            io: false,
            serialize: ExplainSerialize::None,
            format: ExplainFormat::Text,
        }
    }
}

/// v1.45: PG19 `EXPLAIN (SERIALIZE ...)` value (`explain_state.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainSerialize {
    None,
    Text,
    Binary,
}

/// v1.45: PG19 `EXPLAIN (FORMAT ...)` value (`explain_state.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainFormat {
    Text,
    Xml,
    Json,
    Yaml,
}

/// v2.36: one entry of a generic OPTIONS list (PG19 DefElem).
/// In CREATE lists every entry is `Bare` with a value. In ALTER
/// lists (alter_generic_options) an entry may carry ADD / SET /
/// DROP; a bare entry behaves as ADD-if-absent (42710 if present).
#[derive(Clone, Debug, PartialEq)]
pub enum OptAction {
    Bare,
    Add,
    Set,
    Drop,
}

/// v2.36: one generic option (name + optional string value;
/// value is None only for DROP entries).
#[derive(Clone, Debug, PartialEq)]
pub struct FdwOpt {
    pub action: OptAction,
    pub name: String,
    pub value: Option<String>,
}

/// v2.36: a HANDLER / VALIDATOR / CONNECTION clause change in
/// CREATE / ALTER FOREIGN DATA WRAPPER (PG19 fdw_option).
#[derive(Clone, Debug, PartialEq)]
pub enum FdwClause {
    /// Set the function (name as written, base name lowercased).
    Set(String),
    /// NO HANDLER / NO VALIDATOR / NO CONNECTION.
    Clear,
}

/// v2.36: the user side of a USER MAPPING statement (PG19
/// auth_ident / RoleSpec).
#[derive(Clone, Debug, PartialEq)]
pub enum MappingUser {
    /// FOR <role name>.
    Role(String),
    /// FOR PUBLIC (umuser = 0).
    Public,
    /// FOR USER / CURRENT_USER / CURRENT_ROLE: resolved to the
    /// session's current user at execution.
    CurrentUser,
    /// FOR SESSION_USER: resolved to the session user.
    SessionUser,
}

/// v2.48: one item of an ALTER OPERATOR FAMILY ADD/DROP list
/// (PG19 AlterOpFamilyStmt). Types are as written (lowercased idents).
#[derive(Clone, Debug, PartialEq)]
pub enum OpFamilyItem {
    Operator {
        strategy: u32,
        /// Operator name for ADD; None for DROP (PG's DROP form
        /// carries no operator name).
        name: Option<String>,
        types: Vec<String>,
        /// `FOR ORDER BY <family>` / `FOR SEARCH` suffix (ADD only).
        purpose: Option<String>,
    },
    Function {
        number: u32,
        /// Leading (types) list spelled before the function name
        /// (cross-type support functions).
        lead_types: Option<Vec<String>>,
        /// Function name for ADD; None for DROP.
        name: Option<String>,
        types: Vec<String>,
    },
}

/// v2.60: a TEXT SEARCH option value (PG19 DefElem arg): a string /
/// bare-word value (rendered quoted in dictinitoption) or a numeric
/// literal (rendered bare).
#[derive(Clone, Debug, PartialEq)]
pub enum TsOptVal {
    Str(String),
    Num(String),
}

/// v2.60: which TEXT SEARCH object family an ALTER ... RENAME /
/// OWNER / SET SCHEMA targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TsObjKind {
    Dictionary,
    Configuration,
    Parser,
    Template,
}

/// v2.60: ALTER TEXT SEARCH CONFIGURATION actions (PG19
/// AlterTSConfigStmt + the generic rename family, which rides
/// Stmt::AlterTsRename instead).
#[derive(Clone, Debug)]
pub enum TsConfigAction {
    /// ADD MAPPING FOR types WITH dicts.
    AddMapping {
        types: Vec<String>,
        dicts: Vec<String>,
    },
    /// ALTER MAPPING FOR types WITH dicts (replace or add).
    AlterMappingFor {
        types: Vec<String>,
        dicts: Vec<String>,
    },
    /// ALTER MAPPING [FOR types] REPLACE old WITH new.
    AlterMappingReplace {
        types: Option<Vec<String>>,
        old: String,
        new: String,
    },
    /// DROP MAPPING [IF EXISTS] FOR types.
    DropMapping { types: Vec<String>, if_exists: bool },
}

#[derive(Clone, Debug)]
pub enum Stmt {
    /// v2.36: CREATE FOREIGN DATA WRAPPER name [HANDLER f |
    /// NO HANDLER] [VALIDATOR f | NO VALIDATOR] [CONNECTION f |
    /// NO CONNECTION] [OPTIONS (...)] (PG19 CreateFdwStmt). The
    /// parser rejects repeated clauses with 42601 like gram.y's
    /// semantic check ("conflicting or redundant options").
    CreateFdw {
        name: String,
        handler: Option<FdwClause>,
        validator: Option<FdwClause>,
        connection: Option<FdwClause>,
        options: Vec<FdwOpt>,
    },
    /// v2.36: ALTER FOREIGN DATA WRAPPER name <clauses/options>
    /// (PG19 AlterFdwStmt; OWNER TO / RENAME TO ride the generic
    /// arms below as separate variants).
    AlterFdw {
        name: String,
        handler: Option<FdwClause>,
        validator: Option<FdwClause>,
        connection: Option<FdwClause>,
        /// None = no OPTIONS clause present.
        options: Option<Vec<FdwOpt>>,
    },
    AlterFdwOwner {
        name: String,
        new_owner: String,
    },
    AlterFdwRename {
        name: String,
        new_name: String,
    },
    /// v2.36: DROP FOREIGN DATA WRAPPER [IF EXISTS] name [, ...]
    /// [CASCADE|RESTRICT].
    DropFdw {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.36: CREATE SERVER [IF NOT EXISTS] name [TYPE 't']
    /// [VERSION 'v'|NULL] FOREIGN DATA WRAPPER fdw [OPTIONS (...)].
    CreateServer {
        name: String,
        if_not_exists: bool,
        srvtype: Option<String>,
        srvversion: Option<String>,
        fdw: String,
        options: Vec<FdwOpt>,
    },
    /// v2.36: ALTER SERVER name [VERSION 'v'|NULL] [OPTIONS (...)]
    /// (at least one part; parser-enforced).
    AlterServer {
        name: String,
        /// Some(None) = VERSION NULL; None = clause absent.
        srvversion: Option<Option<String>>,
        options: Option<Vec<FdwOpt>>,
    },
    AlterServerOwner {
        name: String,
        new_owner: String,
    },
    AlterServerRename {
        name: String,
        new_name: String,
    },
    DropServer {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.36: CREATE USER MAPPING [IF NOT EXISTS] FOR user
    /// SERVER name [OPTIONS (...)].
    CreateUserMapping {
        if_not_exists: bool,
        user: MappingUser,
        server: String,
        options: Vec<FdwOpt>,
    },
    AlterUserMapping {
        user: MappingUser,
        server: String,
        options: Vec<FdwOpt>,
    },
    DropUserMapping {
        if_exists: bool,
        user: MappingUser,
        server: String,
    },
    /// v2.36: CREATE FOREIGN TABLE (PG19): an ordinary CREATE TABLE
    /// definition plus the SERVER clause and FDW options. The
    /// definition rides TableDef (columns / LIKE / INHERITS /
    /// PARTITION OF all reuse the table machinery); per-column
    /// OPTIONS ride `col_options`, parallel to def.columns as
    /// parsed (exec re-aligns after LIKE/INHERITS expansion).
    CreateForeignTable {
        name: String,
        def: TableDef,
        server: String,
        options: Vec<FdwOpt>,
        /// Per-column OPTIONS keyed by column name (exec aligns
        /// them onto the final column list by name after any
        /// LIKE / INHERITS expansion).
        col_options: Vec<(String, Vec<FdwOpt>)>,
        if_not_exists: bool,
    },
    /// v2.36: DROP FOREIGN TABLE [IF EXISTS] name [, ...]
    /// [CASCADE|RESTRICT].
    DropForeignTable {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.36: IMPORT FOREIGN SCHEMA remote [LIMIT TO (...)|EXCEPT
    /// (...)] FROM SERVER name INTO schema [OPTIONS (...)].
    /// Execution always reaches the FDW handler check (55000 for
    /// handler-less wrappers, which is every wrapper here).
    ImportForeignSchema {
        remote_schema: String,
        server: String,
        into_schema: String,
    },
    /// v2.34: CREATE TABLESPACE name LOCATION 'path' (PG19).
    /// Only the name is modeled (the registry in Database);
    /// location + option names ride along for the PG19
    /// validation in dispatch (absolute path / in-place GUC /
    /// directory existence / recognized parameters).
    CreateTablespace {
        name: String,
        location: String,
        options: Vec<String>,
    },
    CreateTable {
        name: String,
        def: TableDef,
        /// v0.21: true for `CREATE TEMP TABLE` — the table is dropped
        /// if it already exists (session-local semantics approximation
        /// for pg_regress conformance).
        temp: bool,
        /// v2.49: ON COMMIT action (PG19 CreateStmt oncommit):
        /// 0 = none, 1 = PRESERVE ROWS, 2 = DELETE ROWS, 3 = DROP.
        on_commit: u8,
    },
    /// v0.48: `CREATE TABLE ... AS <query>` (CTAS, PG19 createas.c):
    /// the table's columns are inferred from the query's output names
    /// and types; explicit aliases rename them positionally.
    CreateTableAs {
        name: String,
        col_aliases: Vec<String>,
        select: Box<SelectStmt>,
        temp: bool,
        if_not_exists: bool,
        /// `WITH NO DATA` creates the table without populating it.
        with_data: bool,
        /// v2.49: ON COMMIT action, as on CreateTable.
        on_commit: u8,
        /// v1.99: `CREATE TABLE ... AS EXECUTE name [(args)]` (PG19
        /// CreateAsStmt with an ExecuteStmt query). The parser cannot
        /// resolve the prepared statement (session state), so the spec
        /// rides here and server.rs substitutes the bound SELECT into
        /// `select` before dispatch (the v1.58 EXPLAIN EXECUTE pattern);
        /// `select` holds an empty shell while this is `Some`.
        execute: Option<(String, Vec<Expr>)>,
    },
    // --- v0.9: ALTER TABLE ---
    AlterTable {
        name: String,
        /// v0.72: PG19 allows a comma-separated list of actions in one
        /// ALTER TABLE; they run left to right in a single statement.
        actions: Vec<AlterAction>,
        /// v1.97: `ALTER TABLE IF EXISTS ...` — a missing relation is
        /// a NOTICE-level no-op instead of 42P01.
        if_exists: bool,
        /// v1.97: `ALTER TABLE ONLY ...` — no recursion into
        /// inheritance children (PG19 RenameStmt/AlterTableStmt).
        only: bool,
    },
    // --- v0.9: views ---
    CreateView {
        name: String,
        query: String,
        col_aliases: Vec<String>,
        or_replace: bool,
        // v1.95: WITH (security_invoker = ...) / trailing CHECK OPTION.
        security_invoker: bool,
        // v2.65: the explicitly-set reloptions (security_invoker /
        // security_barrier) in written order, for pg_class.
        reloptions: Vec<(String, String)>,
        // v2.18: tri-state (was a bool through v2.17).
        check_option: crate::storage::CheckOption,
        // v1.96: CREATE MATERIALIZED VIEW (+ WITH NO DATA).
        matview: bool,
        with_data: bool,
    },
    DropView {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    // --- v0.9: sequences ---
    CreateSequence {
        name: String,
        if_not_exists: bool,
        opts: SequenceOpts,
    },
    AlterSequence {
        name: String,
        // v0.98: IF EXISTS was parsed but dropped before; now honored
        // (missing sequence -> NOTICE, like PG19).
        if_exists: bool,
        opts: SequenceOpts,
    },
    DropSequence {
        names: Vec<String>,
        if_exists: bool,
        // v2.61: CASCADE was parsed-and-discarded before; a view
        // over a sequence is a real dependency (PG19 pg_depend), so
        // DROP SEQUENCE ... CASCADE must drop it.
        cascade: bool,
    },
    // v2.17: CREATE STATISTICS (extended statistics), modeled after
    // PG19 CreateStatsStmt: optional kinds, items are column names or
    // expression source texts (parsed at execution against the table).
    CreateStatistics {
        /// Schema-qualified name as written (None schema = search path).
        schema: Option<String>,
        name: String,
        /// v2.17: name was auto-generated by the parser (PG
        /// ChooseExtendedStatisticsName); collisions get numeric
        /// suffixes instead of 42P07.
        auto_name: bool,
        if_not_exists: bool,
        /// Kind letters requested ('d'/'f'/'m'); empty = all kinds.
        kinds: Vec<char>,
        /// Items as written: plain identifier or expression text.
        items: Vec<String>,
        table: String,
    },
    DropStatistics {
        names: Vec<(Option<String>, String)>,
        if_exists: bool,
        cascade: bool,
    },
    AlterStatistics {
        schema: Option<String>,
        name: String,
        if_exists: bool,
        action: AlterStatisticsAction,
    },
    // --- v0.22: CREATE TYPE (bounded shell-type support) ---
    CreateType {
        name: String,
        /// Base type from LIKE = <base> in the parenthesized completion
        /// form; None for the bare `CREATE TYPE name;` shell form.
        like_base: Option<String>,
        /// v0.81: `CREATE TYPE name AS (field type, ...)` composite
        /// definition: `(field_name, ColType, composite_type_name)`.
        /// None for the shell and LIKE forms.
        composite: Option<Vec<(String, ColType, Option<String>)>>,
        /// v1.88: `CREATE TYPE name AS RANGE (subtype = T, ...)`:
        /// `(subtype, subtype_named, multirange_type_name)`. None for
        /// the other forms.
        range: Option<(ColType, Option<String>, Option<String>)>,
        /// v2.50: `CREATE TYPE name AS ENUM ('a', 'b', ...)`: the
        /// labels in declaration order (sortorders are assigned
        /// 1,2,3,... at execution). None for the other forms.
        enum_labels: Option<Vec<String>>,
    },
    DropType {
        names: Vec<String>,
        if_exists: bool,
        /// v1.97: CASCADE drops dependent types (domains over the
        /// type, composites containing it) like PG19.
        cascade: bool,
    },
    // --- v1.38: CREATE CAST (bounded): only the WITHOUT FUNCTION
    // (binary) method is executed; WITH FUNCTION / WITH INOUT parse
    // and are honestly rejected at execution time (0A000).
    CreateCast {
        src: String,
        dst: String,
        method: CastMethod,
        context: CastContext,
        /// v2.50: the WITH FUNCTION function name, as written (the
        /// association was previously discarded; RI validation and
        /// SQL/JSON key categorization need it for EXECUTE checks).
        function: Option<String>,
    },
    /// v1.96: DROP CAST (source AS target).
    DropCast {
        src: String,
        dst: String,
        if_exists: bool,
        /// CASCADE/RESTRICT parsed; no dependents are modeled.
        #[allow(dead_code)]
        cascade: bool,
    },
    // --- v0.85: CREATE DOMAIN (bounded): a named type over a base
    // type with optional CHECK constraints, NOT NULL, and DEFAULT.
    // `base_named` carries the named type for a composite or domain
    // base (None for builtins); resolved against the type catalog at
    // execution time.
    CreateDomain {
        name: String,
        base: ColType,
        base_named: Option<String>,
        checks: Vec<CheckDef>,
        not_null: bool,
        default: Option<DefaultExpr>,
        /// v1.92: bit(n)/bit varying(n) typmod of the base type.
        base_bit_typmod: Option<(i32, bool)>,
        /// v2.45: numeric(p,s) typmod of the base type (or of its
        /// element type when the base is an array) — the array
        /// ColType drops it, so it travels beside the base like
        /// the bit typmod does.
        base_numeric_typmod: Option<(u32, i32)>,
        /// v2.54 fix round: char/varchar typmod of the base type
        /// (or of its element type when the base is an array) —
        /// `(length, varying)`; travels beside the base for the
        /// same reason as the numeric typmod.
        base_char_typmod: Option<(i32, bool)>,
        /// v2.21: the domain's declared `COLLATE name`, when written
        /// (PG19 DefineDomain: a domain carries a default collation
        /// for its columns).
        collate: Option<String>,
    },
    /// v2.21: `CREATE COLLATION [IF NOT EXISTS] name
    /// { FROM existing | ( [LOCALE = s] [LC_COLLATE = s]
    /// [LC_CTYPE = s] [PROVIDER = icu|libc|builtin]
    /// [DETERMINISTIC = bool] [VERSION = s] [RULES = s] ) }`
    /// (PG19 DefineCollation in commands/collationcmds.c).
    CreateCollation {
        name: String,
        if_not_exists: bool,
        from: Option<String>,
        provider: Option<String>,
        locale: Option<String>,
        lc_collate: Option<String>,
        lc_ctype: Option<String>,
        deterministic: Option<bool>,
    },
    /// v2.21: `DROP COLLATION [IF EXISTS] name [, ...]
    /// [CASCADE|RESTRICT]`.
    DropCollation {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.21: `ALTER COLLATION name { RENAME TO n | OWNER TO r |
    /// SET SCHEMA s | REFRESH VERSION }` — exactly one action is
    /// Some/true.
    AlterCollation {
        name: String,
        rename_to: Option<String>,
        owner_to: Option<String>,
        set_schema: Option<String>,
        refresh_version: bool,
    },
    /// v2.21: `ALTER DATABASE name REFRESH COLLATION VERSION`
    /// (PG19 AlterDatabaseRefreshCollVersionStmt): the engine's
    /// recorded database collation version is a constant, so this
    /// validates the database name and succeeds.
    AlterDatabaseRefreshCollation {
        name: String,
    },
    /// v2.60: `CREATE TEXT SEARCH DICTIONARY [IF NOT EXISTS] name
    /// ( option = value [, ...] )` — the Template option is one of
    /// the options (PG19 DefineTSDictionary / TSConfig grammar:
    /// defelems). Option names keep their token spelling class:
    /// (name, was_quoted, value).
    CreateTsDict {
        name: String,
        if_not_exists: bool,
        options: Vec<(String, bool, TsOptVal)>,
    },
    /// v2.60: `ALTER TEXT SEARCH DICTIONARY name ( options )`.
    AlterTsDict {
        name: String,
        options: Vec<(String, bool, TsOptVal)>,
    },
    /// v2.60: `DROP TEXT SEARCH DICTIONARY [IF EXISTS] name [, ...]
    /// [CASCADE|RESTRICT]`.
    DropTsDict {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.60: `CREATE TEXT SEARCH CONFIGURATION [IF NOT EXISTS] name
    /// ( PARSER = p | COPY = c )`.
    CreateTsConfig {
        name: String,
        if_not_exists: bool,
        parser: Option<String>,
        copy: Option<String>,
    },
    /// v2.60: `ALTER TEXT SEARCH CONFIGURATION name <action>`.
    AlterTsConfig {
        name: String,
        action: TsConfigAction,
    },
    /// v2.60: `DROP TEXT SEARCH CONFIGURATION [IF EXISTS] ...`.
    DropTsConfig {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.60: `CREATE TEXT SEARCH PARSER [IF NOT EXISTS] name
    /// ( START = f, GETTOKEN = f, END = f, LEXTYPES = f
    /// [, HEADLINE = f] )`.
    CreateTsParser {
        name: String,
        if_not_exists: bool,
        start: String,
        gettoken: String,
        end: String,
        lextypes: String,
        headline: Option<String>,
    },
    /// v2.60: `DROP TEXT SEARCH PARSER [IF EXISTS] ...`.
    DropTsParser {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.60: `CREATE TEXT SEARCH TEMPLATE [IF NOT EXISTS] name
    /// ( [INIT = f,] LEXIZE = f )`.
    CreateTsTemplate {
        name: String,
        if_not_exists: bool,
        init: Option<String>,
        lexize: String,
    },
    /// v2.60: `DROP TEXT SEARCH TEMPLATE [IF EXISTS] ...`.
    DropTsTemplate {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.60: `ALTER TEXT SEARCH {DICTIONARY|CONFIGURATION|PARSER|
    /// TEMPLATE} name { RENAME TO n | OWNER TO r | SET SCHEMA s }`.
    AlterTsRename {
        kind: TsObjKind,
        name: String,
        rename_to: Option<String>,
        owner_to: Option<String>,
        set_schema: Option<String>,
    },
    DropDomain {
        names: Vec<String>,
        if_exists: bool,
        /// v2.54: CASCADE | RESTRICT (was parsed and discarded).
        cascade: bool,
    },
    // --- v0.97: ALTER DOMAIN (PG19 AlterDomainStmt, bounded) ---
    AlterDomain {
        name: String,
        action: AlterDomainAction,
    },
    /// v1.09: `ALTER FUNCTION name(argtypes) {VOLATILE|STABLE|IMMUTABLE}`
    /// (PG19 AlterFunctionStmt, volatility action only).
    /// v1.96: `owner` carries ALTER FUNCTION ... OWNER TO instead
    /// (volatility is then meaningless).
    AlterFunction {
        name: String,
        arg_types: Vec<String>,
        volatility: FuncVolatility,
        owner: Option<String>,
        /// v2.09: `SECURITY DEFINER` (Some(true)) / `SECURITY
        /// INVOKER` (Some(false)) action; None for other actions.
        security: Option<bool>,
        /// v2.16: `SET SCHEMA new_schema` action (PG19
        /// AlterObjectSchemaStmt); None for other actions.
        set_schema: Option<String>,
        /// v2.54: strictness action — `STRICT` / `RETURNS NULL ON
        /// NULL INPUT` (Some(true)), `CALLED ON NULL INPUT`
        /// (Some(false)); None for other actions.
        strict: Option<bool>,
    },
    // --- v0.86: CREATE FUNCTION (bounded): SQL-language and internal
    // functions, plus bounded plpgsql (v0.97: single-RETURN bodies
    // desugared to SQL at CREATE). Only `LANGUAGE sql`, `LANGUAGE
    // plpgsql` and `LANGUAGE internal` are supported; any other
    // language (C, ...) is rejected at parse time with 42601. `args` carries the optional argument
    // names (for named references like `t.col` in the body) and the
    // declared type names. `body` is the raw function-body string;
    // the executor parses it once at CREATE time. `or_replace`
    // implements CREATE OR REPLACE (42723 without it on duplicates).
    // v1.32: `lang_name` is the raw LANGUAGE name as written (PG19
    // parses any name; the executor resolves it, 42883 if unknown).
    CreateFunction {
        name: String,
        args: Vec<FuncArg>,
        ret_type: String,
        returns_set: bool,
        lang_name: String,
        body: String,
        or_replace: bool,
        volatility: FuncVolatility,
        strict: bool,
        /// v1.96: SECURITY DEFINER (body runs as the function owner).
        security_definer: bool,
        /// v2.37: LEAKPROOF (PG19: only a superuser may define one).
        leakproof: bool,
        /// v1.96: CREATE PROCEDURE (stored as a void function flagged
        /// as a procedure; PG keeps a separate namespace).
        procedure: bool,
        /// v2.04: RETURNS TABLE declared columns (name, type name).
        table_cols: Vec<(String, String)>,
    },
    DropFunction {
        name: String,
        arg_types: Vec<String>,
        /// v2.12 finishing: per-argument mode codes as written in the
        /// DROP list (ArgMode::code), parallel to `arg_types`;
        /// u8::MAX where the statement wrote no mode keyword (PG19
        /// treats a modeless entry as a wildcard when matching the
        /// full argument list). Empty when `args_omitted`.
        arg_modes: Vec<u8>,
        if_exists: bool,
        /// v0.87: PG19 CASCADE/RESTRICT (RESTRICT is the default).
        cascade: bool,
        /// v1.96: DROP PROCEDURE (vs DROP FUNCTION).
        procedure: bool,
        /// v1.96 finishing pass: the argument list was omitted
        /// entirely (PG19 allows `DROP FUNCTION name` when the name
        /// is unambiguous); exec resolves the sole overload.
        args_omitted: bool,
        /// v1.96 finishing pass: DROP ROUTINE — either kind matches.
        any_kind: bool,
    },
    /// v1.96: CALL proc(args) (PG19 CallStmt).
    CallProc {
        name: String,
        args: Vec<Expr>,
    },
    // --- v1.00: CREATE TRIGGER (bounded, PG19 `CreateTrigStmt`) ---
    CreateTrigger {
        name: String,
        table: String,
        timing: TriggerTiming,
        /// Bitmask of `trig_event::*`.
        events: u8,
        for_each_row: bool,
        function: String,
        /// `EXECUTE FUNCTION f(args)` argument source texts.
        args: Vec<String>,
        /// v1.00: `WHEN (...)` — parsed and (v2.09) stored on the
        /// trigger and evaluated per row at fire time.
        when: Option<Expr>,
        /// `CONSTRAINT` triggers are cataloged; enforcement is a gap.
        is_constraint: bool,
        /// v2.09: constraint-trigger attributes (PG19
        /// ConstraintAttributeSpec): DEFERRABLE / INITIALLY DEFERRED /
        /// [NOT] ENFORCED, plus the `FROM <table>` referenced table
        /// and the `UPDATE OF` column list.
        deferrable: bool,
        initially_deferred: bool,
        enforced: bool,
        constr_rel: Option<String>,
        update_cols: Vec<String>,
        /// v2.09: REFERENCING transition tables were declared.
        has_transition: bool,
        /// v2.14: CREATE OR REPLACE TRIGGER (PG19 opt_or_replace;
        /// constraint triggers reject it in the executor, per gram.y).
        or_replace: bool,
        /// v2.14: REFERENCING OLD/NEW TABLE names.
        old_table: Option<String>,
        new_table: Option<String>,
    },
    // --- v2.19: CREATE RULE (PG19 RuleStmt) ---
    CreateRule {
        name: String,
        or_replace: bool,
        /// Event relation name as written (may be schema-qualified).
        relation: String,
        /// One of `rule_event::*`.
        event: u8,
        condition: Option<Expr>,
        condition_text: Option<String>,
        instead: bool,
        nothing: bool,
        actions: Vec<RuleAction>,
    },
    /// v2.19: `DROP RULE [IF EXISTS] name ON relation [CASCADE|RESTRICT]`.
    DropRule {
        name: String,
        relation: String,
        if_exists: bool,
        cascade: bool,
    },
    /// v2.19: `ALTER RULE name ON relation RENAME TO new_name`
    /// (PG19 RenameStmt OBJECT_RULE).
    AlterRuleRename {
        name: String,
        relation: String,
        new_name: String,
    },
    /// v2.19: `NOTIFY channel [, 'payload']` (PG19 NotifyStmt).
    /// The engine has no LISTEN/NOTIFY delivery fabric; the
    /// statement is accepted and completes with the NOTIFY tag
    /// (rule actions use it — PG19 gram.y allows NOTIFY as a rule
    /// action).
    Notify {
        channel: String,
        payload: Option<String>,
    },
    /// v2.14: `COMMENT ON TRIGGER name ON table IS ...` — comments
    /// are not stored; the statement is a catalog no-op returning
    /// the COMMENT tag (PG19 stores it in pg_description, which this
    /// engine does not materialize for triggers).
    CommentOnTrigger {
        name: String,
        table: String,
    },
    /// v2.15: `COMMENT ON CONSTRAINT name ON table IS ...` — same
    /// no-op-with-validation treatment as CommentOnTrigger.
    /// v2.54: the comment text is carried (and stored in
    /// Database::obj_comments, read back by obj_description).
    CommentOnConstraint {
        name: String,
        table: String,
        comment: Option<String>,
    },
    /// v2.16: `COMMENT ON <object> ... IS 'text' | NULL` for the
    /// general object family (PG19 gram.y CommentStmt). `target` is
    /// the object-kind keyword as written (table, index, column,
    /// view, sequence, type, domain, function, aggregate, role,
    /// statistics, collation, ...); `name` is the object name as
    /// written (for COLUMN: the table; for FUNCTION/AGGREGATE the
    /// name without its argument list); `sub` carries the column
    /// name (COLUMN), the relation (RULE), the domain (CONSTRAINT
    /// ON DOMAIN), or the argument-type list text
    /// (FUNCTION/AGGREGATE). Comments are validated against the
    /// catalog where the engine models the object and otherwise
    /// accepted as a catalog no-op (pg_description is not
    /// materialized; same precedent as CommentOnTrigger).
    CommentOn {
        target: String,
        name: String,
        sub: Option<String>,
        comment: Option<String>,
    },
    /// v2.16: `ALTER INDEX [IF EXISTS] name <action>` (PG19
    /// AlterTableStmt with OBJECT_INDEX / RenameStmt).
    AlterIndex {
        name: String,
        if_exists: bool,
        action: AlterIndexAction,
    },
    /// v2.09: `ALTER TRIGGER name ON table RENAME TO new_name`
    /// (PG19 RenameStmt OBJECT_TRIGGER).
    AlterTriggerRename {
        name: String,
        table: String,
        new_name: String,
    },
    /// v1.00: `DROP TRIGGER [IF EXISTS] name ON table [CASCADE|RESTRICT]`.
    DropTrigger {
        name: String,
        table: String,
        if_exists: bool,
        cascade: bool,
    },
    /// v0.86: `DROP OPERATOR [IF EXISTS] name (lefttype, righttype)`.
    DropOperator {
        name: String,
        leftarg: Option<String>,
        rightarg: Option<String>,
        if_exists: bool,
        /// v0.87: PG19 CASCADE/RESTRICT (RESTRICT is the default).
        cascade: bool,
    },
    // --- v0.86: CREATE OPERATOR (bounded): registers a user-defined
    // operator name mapping to a function (`PROCEDURE`). Only the
    // equality use in `[NOT] IN` subqueries is wired to user operators;
    // general expression use stays 42601.
    CreateOperator {
        name: String,
        procedure: String,
        leftarg: Option<String>,
        rightarg: Option<String>,
        commutator: Option<String>,
        negator: Option<String>,
        hashes: bool,
        merges: bool,
    },
    // --- v2.23: CREATE OPERATOR CLASS [DEFAULT] FOR TYPE t USING
    // method AS OPERATOR n opspec, FUNCTION n fname(types), ... —
    // only the items the engine models are kept: OPERATOR 1 (the
    // equality operator) and FUNCTION 2 (the extended hash
    // function). Other items are parsed and discarded.
    CreateOperatorClass {
        name: String,
        is_default: bool,
        for_type: String,
        method: String,
        /// v2.48: the FAMILY name clause, when spelled.
        family: Option<String>,
        eq_operator: Option<String>,
        eq_leftarg: Option<String>,
        eq_rightarg: Option<String>,
        /// v2.50: the btree OPERATOR 3 (equality) operator name, as
        /// written. Previously discarded like strategies 2/4/5; RI
        /// validation needs it to find the equality operator's
        /// function for its EXECUTE check.
        btree_eq_operator: Option<String>,
        hash_function: Option<String>,
        hash_arg_types: Vec<String>,
    },
    // --- v2.23: DROP OPERATOR CLASS [IF EXISTS] name USING method.
    DropOperatorClass {
        name: String,
        method: String,
        if_exists: bool,
        cascade: bool,
    },
    // --- v2.23: ALTER OPERATOR CLASS/FAMILY name USING method
    // SET SCHEMA schema (the only ALTER OPERATOR CLASS form in
    // the regress corpus).
    AlterOperatorClassSchema {
        name: String,
        method: String,
        new_schema: String,
    },
    // --- v2.48: OPERATOR FAMILY statements. Families are not
    // modeled (opclasses record no family; FK/index equality is
    // type-driven), so these are catalog no-ops with PG command
    // tags — they exist so the opfamily DDL in foreign_key.sql /
    // alter_generic.sql parses and completes.
    CreateOperatorFamily {
        name: String,
        method: String,
    },
    DropOperatorFamily {
        name: String,
        method: String,
        if_exists: bool,
        cascade: bool,
    },
    AlterOperatorFamilyItems {
        name: String,
        method: String,
        drop: bool,
        items: Vec<OpFamilyItem>,
    },
    // --- v0.11: roles and privileges ---
    CreateRole {
        name: String,
        login: bool,
        superuser: bool,
        /// v1.95: BYPASSRLS (PG19 `rolbypassrls`); default false.
        bypassrls: bool,
        /// v1.96: INHERIT (default) / NOINHERIT.
        inherit: bool,
        /// v1.96: CREATEROLE / CREATEDB attributes.
        createrole: bool,
        createdb: bool,
        /// v1.96 finishing pass: REPLICATION attribute.
        replication: bool,
        /// v1.96: `IN ROLE x` / `ROLE x` — groups the new role joins,
        /// as (group, admin_option) pairs.
        member_of: Vec<(String, bool)>,
        /// v1.96: `USER x` / `ADMIN x` (CREATE GROUP) — roles that join
        /// the new group, as (member, admin_option) pairs.
        members: Vec<(String, bool)>,
        /// Cleartext password from PASSWORD '...'; hashed into a SCRAM
        /// verifier at execution. None = no password (trust-only).
        password: Option<String>,
        /// CONNECTION LIMIT n; None = unlimited (-1).
        connlimit: Option<i32>,
        /// VALID UNTIL 'timestamp'; None = never expires.
        valid_until: Option<String>,
    },
    AlterRole {
        name: String,
        login: Option<bool>,
        superuser: Option<bool>,
        /// v1.95: BYPASSRLS / NOBYPASSRLS; None = leave unchanged.
        bypassrls: Option<bool>,
        /// v1.96: INHERIT / NOINHERIT; None = unchanged.
        inherit: Option<bool>,
        /// v1.96: CREATEROLE / CREATEDB; None = unchanged.
        createrole: Option<bool>,
        createdb: Option<bool>,
        /// v1.96 finishing pass: REPLICATION; None = unchanged.
        replication: Option<bool>,
        /// Some(Some(pw)) = set password, Some(None) = PASSWORD NULL
        /// (remove), None = leave unchanged.
        password: Option<Option<String>>,
        connlimit: Option<i32>,
        /// Some(ts) = set expiry, None = leave unchanged. There is no
        /// way to clear an expiry except VALID UNTIL 'infinity'.
        valid_until: Option<String>,
    },
    DropRole {
        names: Vec<String>,
        if_exists: bool,
    },
    /// v1.95: `CREATE POLICY name ON table ...` (PG19 CreatePolicyStmt).
    CreatePolicy {
        name: String,
        table: String,
        permissive: bool,
        cmd: PolicyCmd,
        /// Empty = TO PUBLIC (PG19's default when TO is omitted).
        roles: Vec<String>,
        using_expr: Option<Expr>,
        check_expr: Option<Expr>,
        using_sql: Option<String>,
        check_sql: Option<String>,
    },
    /// v1.95: `ALTER POLICY name ON table ...` (PG19 AlterPolicyStmt).
    /// Every field is optional; at least one change is present.
    AlterPolicy {
        name: String,
        table: String,
        rename_to: Option<String>,
        /// Some(roles) replaces the TO list (empty = PUBLIC).
        roles: Option<Vec<String>>,
        using_expr: Option<Expr>,
        check_expr: Option<Expr>,
        using_sql: Option<String>,
        check_sql: Option<String>,
        /// True when a USING clause was present (distinguishes
        /// "replace with this expr" from "leave unchanged" — the
        /// expr itself is in `using_expr`).
        has_using: bool,
        has_check: bool,
    },
    /// v1.95: `DROP POLICY [IF EXISTS] name ON table` (PG19 DropPolicyStmt).
    DropPolicy {
        name: String,
        table: String,
        if_exists: bool,
        cascade: bool,
    },
    Grant {
        privs: Vec<PrivSpec>,
        object: GrantObject,
        grantees: Vec<String>,
        /// v1.96: GRANTED BY clause; None = current user.
        granted_by: Option<Grantor>,
        /// v1.96: WITH GRANT OPTION (parsed; grant-option bits are not
        /// tracked per ACL entry — see v196 scope hold-backs).
        grant_option: bool,
    },
    Revoke {
        privs: Vec<PrivSpec>,
        object: GrantObject,
        grantees: Vec<String>,
        granted_by: Option<Grantor>,
        /// v1.96: REVOKE GRANT OPTION FOR — validates, bits unchanged.
        grant_option_for: bool,
        /// Parsed for completeness; dependent-object cascades are not
        /// modeled (no grant-option chains in the ACL store).
        #[allow(dead_code)]
        cascade: bool,
    },
    /// GRANT role [, ...] TO role [, ...] — role membership.
    GrantRole {
        roles: Vec<String>,
        grantees: Vec<String>,
        /// v1.96: WITH ADMIN/INHERIT/SET options; None = PG default.
        admin: Option<bool>,
        inherit: Option<bool>,
        set: Option<bool>,
        granted_by: Option<Grantor>,
    },
    /// REVOKE role [, ...] FROM role [, ...] — remove membership.
    RevokeRole {
        roles: Vec<String>,
        grantees: Vec<String>,
        /// v1.96: REVOKE {ADMIN|INHERIT|SET|GRANT} OPTION FOR:
        /// Some('a'|'i'|'s') clears only that option; None = full revoke.
        option_for: Option<char>,
        granted_by: Option<Grantor>,
        cascade: bool,
    },
    /// v1.96: ALTER GROUP name ADD USER ... / DROP USER ... / RENAME TO.
    AlterGroup {
        name: String,
        add: Vec<String>,
        drop: Vec<String>,
        rename_to: Option<String>,
    },
    /// v1.96: LOCK [TABLE] name [, ...] IN mode MODE [NOWAIT].
    LockTable {
        names: Vec<String>,
        mode: String,
        nowait: bool,
    },
    /// v1.96: ALTER DEFAULT PRIVILEGES [FOR ROLE r] GRANT/REVOKE privs
    /// ON kind TO/FROM roles. kind: 'r' tables, 'S' sequences,
    /// 'f' functions/routines, 'T' types, 'n' schemas, 'l' large objects.
    /// v1.96: CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION role].
    /// v2.15: schema elements (PG19 CreateSchemaStmt's element list —
    /// CREATE TABLE/VIEW/INDEX/SEQUENCE statements executed inside
    /// the new schema).
    CreateSchema {
        name: String,
        if_not_exists: bool,
        authorization: Option<String>,
        elements: Vec<Stmt>,
    },
    /// v2.02: CREATE PUBLICATION name [FOR ALL TABLES [EXCEPT (...)] |
    /// FOR TABLE t [(cols)] [, ...] | FOR TABLES IN SCHEMA s [, ...]]
    /// [WITH (publish = '...' | publish_via_partition_root = bool |
    /// publish_generated_columns = ...)]; an empty spec is a bare
    /// publication publishing nothing. `publish` is None when the WITH
    /// clause does not name it (PG default: all actions).
    CreatePublication {
        name: String,
        all_tables: bool,
        all_sequences: bool,
        except_tables: Vec<String>,
        tables: Vec<String>,
        schemas: Vec<String>,
        publish: Option<(bool, bool, bool, bool)>,
        via_partition_root: Option<bool>,
        /// v2.03: per-table (name, column list, row filter), parallel
        /// to `tables`.
        table_specs: Vec<(String, Option<Vec<String>>, Option<Expr>)>,
        /// v2.03: publish_generated_columns option value.
        publish_generated_columns: Option<String>,
    },
    /// v2.02: DROP PUBLICATION [IF EXISTS] name [, ...] [CASCADE|RESTRICT].
    DropPublication {
        names: Vec<String>,
        if_exists: bool,
    },
    /// v2.02: ALTER PUBLICATION name {ADD|DROP|SET} {TABLE ... |
    /// TABLES IN SCHEMA ... | ALL TABLES [EXCEPT (...)] | ALL
    /// SEQUENCES} | SET (publish = ...) | OWNER TO r | RENAME TO n.
    /// `action` is 'a' add, 'd' drop, 's' set-tables, 'p'
    /// set-publish-options, 'o' owner, 'r' rename.
    AlterPublication {
        name: String,
        action: char,
        all_tables: bool,
        all_sequences: bool,
        except_tables: Vec<String>,
        tables: Vec<String>,
        schemas: Vec<String>,
        publish: Option<(bool, bool, bool, bool)>,
        via_partition_root: Option<bool>,
        new_value: Option<String>,
        /// v2.03: per-table specs, parallel to `tables`.
        table_specs: Vec<(String, Option<Vec<String>>, Option<Expr>)>,
        /// v2.03: publish_generated_columns option value.
        publish_generated_columns: Option<String>,
    },
    /// v2.04: COMMENT ON PUBLICATION name IS 'text' | NULL — the
    /// only COMMENT ON arm this engine models (it backs
    /// obj_description over pg_publication in publication.sql).
    CommentPublication {
        name: String,
        comment: Option<String>,
    },
    /// v1.96: DROP SCHEMA [IF EXISTS] name [, ...] [CASCADE|RESTRICT].
    DropSchema {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    /// v1.96: REINDEX [(CONCURRENTLY)] {TABLE|INDEX|SCHEMA|DATABASE}.
    Reindex {
        kind: char,
        name: Option<String>,
        concurrently: bool,
    },
    /// v1.96: CLUSTER [name [USING index]].
    ClusterStmt {
        name: Option<String>,
        index: Option<String>,
    },
    /// v1.96: REASSIGN OWNED BY role [, ...] TO role.
    ReassignOwned {
        from: Vec<String>,
        to: String,
    },
    /// v1.96: DROP OWNED BY role [, ...] [CASCADE|RESTRICT].
    DropOwned {
        roles: Vec<String>,
        cascade: bool,
    },
    /// v1.96: REFRESH MATERIALIZED VIEW [CONCURRENTLY] name.
    RefreshMatView {
        name: String,
        concurrently: bool,
        /// v1.96: WITH DATA (default) vs WITH NO DATA.
        with_data: bool,
    },
    /// v1.96/v2.06: SET CONSTRAINTS {ALL | name [, ...]} {DEFERRED |
    /// IMMEDIATE}. v2.06 gives it real per-transaction semantics.
    /// `names == None` means ALL.
    SetConstraints {
        names: Option<Vec<String>>,
        deferred: bool,
    },
    /// v1.96: ALTER SCHEMA name OWNER TO role.
    AlterSchemaOwner {
        name: String,
        new_owner: String,
    },
    /// v1.96 finishing pass: ALTER SCHEMA name RENAME TO new_name.
    AlterSchemaRename {
        name: String,
        new_name: String,
    },
    /// v1.96: ALTER DATABASE name OWNER TO role (the engine hosts a
    /// single database; the owner change is validated, not stored).
    AlterDatabaseOwner {
        name: String,
        new_owner: String,
    },
    /// v1.96: `DO <plpgsql body>` — anonymous code block.
    DoBlock {
        body: String,
    },
    /// v1.96: ALTER TYPE name <attribute actions>. v1.97: full
    /// attribute grammar (ADD / ALTER [SET DATA] TYPE / DROP /
    /// RENAME ATTRIBUTE, comma-separated, CASCADE/RESTRICT each).
    AlterType {
        name: String,
        actions: Vec<AlterTypeAction>,
    },
    /// v1.97: ALTER VIEW / ALTER MATERIALIZED VIEW name
    /// RENAME COLUMN old TO new (PG19 RenameStmt on a view).
    AlterViewRenameColumn {
        name: String,
        old: String,
        new: String,
    },
    /// v1.96: CREATE AGGREGATE name(args) (sfunc, stype, ...).
    CreateAggregate {
        name: String,
        arg_types: Vec<String>,
        sfunc: String,
        stype: String,
        finalfunc: Option<String>,
        initcond: Option<String>,
        /// v1.96 finishing pass: moving-aggregate / parallel
        /// properties, validated at CREATE (PG19 aggregate.c).
        msfunc: Option<String>,
        minvfunc: Option<String>,
        mstype: Option<String>,
        parallel: Option<String>,
        /// v2.41: CREATE OR REPLACE AGGREGATE.
        or_replace: bool,
        /// v2.41: ordered-set aggregate (`type ORDER BY type` in
        /// the argument list) and the HYPOTHETICAL flag option.
        ordered_set: bool,
        hypothetical: bool,
        sort_types: Vec<String>,
        /// v2.41: combine / serialization function options,
        /// validated at CREATE (PG19 aggregate.c checks).
        combinefunc: Option<String>,
        serialfunc: Option<String>,
        deserialfunc: Option<String>,
        /// v2.59: FINALFUNC_MODIFY option text (read_only / shareable /
        /// read_write), recorded for pg_aggregate.aggfinalmodify.
        finalfunc_modify: Option<String>,
    },
    /// v2.41: ALTER AGGREGATE name(args) RENAME TO new_name.
    AlterAggregateRename {
        name: String,
        arg_types: Vec<String>,
        sort_types: Vec<String>,
        new_name: String,
    },
    /// v1.96: DROP AGGREGATE [IF EXISTS] name(args).
    DropAggregate {
        name: String,
        arg_types: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    AlterDefaultPrivileges {
        target_role: Option<String>,
        revoke: bool,
        privs: Vec<PrivSpec>,
        kind: char,
        grantees: Vec<String>,
        grant_option_for: bool,
        /// v1.96: IN SCHEMA names (validated; rules stay global in
        /// this single-namespace engine).
        schemas: Vec<String>,
    },
    Insert {
        table: String,
        /// v2.43: `INSERT INTO t [AS] alias` (PG19 InsertStmt.relation
        /// carries a range alias; it replaces the table name as the
        /// qualifier for ON CONFLICT / RETURNING references).
        alias: Option<String>,
        /// v2.28: `OVERRIDING {SYSTEM|USER} VALUE` (PG19): Some(b's')
        /// = SYSTEM, Some(b'u') = USER, None = clause absent.
        overriding: Option<u8>,
        /// v0.84: targets carry PG19 indirection (`f2[1]`, `f3.if2`).
        columns: Option<Vec<InsertTarget>>,
        rows: Vec<Vec<InsertValue>>,
        /// v0.10: `INSERT INTO ... SELECT ...` source (mutually exclusive
        /// with `rows`).
        select: Option<SelectStmt>,
        /// v0.10: `ON CONFLICT ...`.
        on_conflict: Option<OnConflict>,
        /// v0.10: `RETURNING ...`.
        returning: Vec<SelectItem>,
        /// v0.10: `WITH ...` CTEs visible to the statement.
        with: Vec<CteDef>,
    },
    Select(SelectStmt),
    DropTable {
        if_exists: bool,
        names: Vec<String>,
        cascade: bool,
    },
    // --- v0.5: UPDATE / DELETE with MVCC semantics
    Update {
        table: String,
        /// v2.43: `UPDATE ONLY t` — without ONLY, DML expands over
        /// the inheritance descendants (PG19).
        only: bool,
        /// v0.76: optional table alias (`UPDATE t AS x ...`).
        alias: Option<String>,
        /// (column, expression) assignments.
        sets: Vec<(String, Expr)>,
        /// v0.76: `FROM` items (PG19 `UPDATE ... FROM`).
        from: Vec<FromItem>,
        /// v0.22: full predicate expression (was `Vec<WhereCond>` limited
        /// to `col = literal`). Parsed with `parse_or`, like SELECT's
        /// WHERE and ON CONFLICT DO UPDATE's WHERE.
        where_: Option<Expr>,
        /// v0.10: `RETURNING ...`.
        returning: Vec<SelectItem>,
        /// v0.10: `WITH ...` CTEs visible to the statement.
        with: Vec<CteDef>,
    },
    Delete {
        table: String,
        /// v2.43: `DELETE FROM ONLY t` — without ONLY, DML expands
        /// over the inheritance descendants (PG19).
        only: bool,
        /// v0.65: optional table alias (`DELETE FROM t AS dt`); the
        /// alias is the qualifier visible in WHERE/RETURNING, like PG.
        alias: Option<String>,
        /// v0.74: `USING <from-items>` — extra tables the WHERE clause
        /// may reference (PG19), like SELECT's FROM.
        using: Vec<FromItem>,
        /// v0.22: full predicate expression (was `Vec<WhereCond>`).
        where_: Option<Expr>,
        /// v0.10: `RETURNING ...`.
        returning: Vec<SelectItem>,
        /// v0.10: `WITH ...` CTEs visible to the statement.
        with: Vec<CteDef>,
    },
    // --- v2.01: MERGE (PG19 MergeStmt) -------------------------------------
    Merge {
        table: String,
        /// Optional target alias (`MERGE INTO t AS x`); the alias is the
        /// visible qualifier for target columns, like UPDATE/DELETE.
        alias: Option<String>,
        /// The USING source: one table_ref as a FROM list (joins fold to
        /// a single item, like SELECT's FROM).
        source: Vec<FromItem>,
        /// The ON join condition.
        on: Expr,
        whens: Vec<MergeWhen>,
        /// `RETURNING ...` (PG17 shape: target/source columns,
        /// merge_action(), old/new).
        returning: Vec<SelectItem>,
        /// `WITH ...` CTEs visible to the statement.
        with: Vec<CteDef>,
    },
    // --- v0.16: TRUNCATE ----------------------------------------------------
    Truncate {
        tables: Vec<String>,
        /// `RESTART IDENTITY`: reset sequences owned by the truncated
        /// tables (without it, sequences are untouched).
        restart_identity: bool,
        /// `CASCADE`: skip the referenced-by-foreign-key check (without
        /// it, truncating an FK-referenced table is an error, like PG).
        cascade: bool,
    },
    // --- v0.16: SQL cursors --------------------------------------------------
    Declare {
        name: String,
        query: SelectStmt,
        with_hold: bool,
    },
    Fetch {
        name: String,
        dir: FetchDir,
    },
    Close {
        /// None = `CLOSE ALL`.
        name: Option<String>,
    },
    Move {
        name: String,
        dir: FetchDir,
    },
    // --- v0.10: COPY -------------------------------------------------------
    Copy {
        table: String,
        columns: Option<Vec<String>>,
        /// true = `TO STDOUT`, false = `FROM STDIN`.
        to_stdout: bool,
        options: CopyOptions,
        /// v2.37: `COPY (query) TO STDOUT` — the parenthesized query
        /// form (table/columns unused when present).
        query: Option<Box<SelectStmt>>,
    },
    // --- v0.3: transaction control (handled by the session, not the executor)
    Begin {
        level: Option<IsolationLevel>,
        /// v0.15: READ ONLY / READ WRITE mode (None = not specified).
        /// Parsed for PostgreSQL syntax compatibility; not yet enforced.
        read_only: Option<bool>,
        /// v0.15: [NOT] DEFERRABLE mode (None = not specified).
        /// Parsed for PostgreSQL syntax compatibility; not yet enforced.
        deferrable: Option<bool>,
    },
    Commit {
        /// v0.15: COMMIT AND CHAIN — commit, then immediately start a new
        /// transaction with the same characteristics (SQL standard).
        chain: bool,
    },
    Rollback {
        /// v0.15: ROLLBACK AND CHAIN.
        chain: bool,
    },
    Savepoint {
        name: String,
    },
    RollbackTo {
        name: String,
    },
    Release {
        name: String,
    },
    // --- v0.4: checkpoint (handled by the session, not the executor)
    // v2.34: PG19 utility options (MODE / FLUSH_UNLOGGED), validated
    // at execution like ExecCheckpoint.
    Checkpoint {
        options: Vec<(String, Option<String>)>,
    },
    // --- v0.5: vacuum (handled by the session, not the executor)
    Vacuum {
        table: Option<String>,
        verbose: bool,
        // v0.14: `VACUUM ANALYZE` also collects planner statistics.
        analyze: bool,
        // v2.30: the first table's optional column list
        // (`VACUUM ANALYZE t (a, b)`), validated by the ANALYZE side.
        table_cols: Vec<String>,
        // v2.30: additional (table, column list) pairs from a
        // multi-table list (`VACUUM ANALYZE t1, t2 (a), t3` — PG19
        // vacuum grammar allows a list; `table` carries the first
        // entry).
        more_tables: Vec<(String, Vec<String>)>,
        // v2.34: BUFFER_USAGE_LIMIT option value in kB (bare
        // integers are kB; strings carry units), whether the
        // literal overflowed int4, and whether FULL appeared in
        // the same option list (PG19 vacuum.c validation runs at
        // execution).
        buffer_usage_limit_kb: Option<i64>,
        buffer_usage_overflow: bool,
        buffer_usage_full: bool,
        /// v2.44: PARALLEL option: None = absent, Some(None) =
        /// bare PARALLEL (no degree), Some(Some(n)) = degree.
        /// Validated at execution like BUFFER_USAGE_LIMIT (PG19
        /// gram.y / vacuum.c).
        parallel: Option<Option<i64>>,
    },
    // --- v0.8: secondary indexes
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<IndexColSpec>,
        unique: bool,
        if_not_exists: bool,
        /// v0.88: partial-index predicate source (`WHERE ...`), if any.
        predicate: Option<String>,
        /// v2.08: NULLS NOT DISTINCT (only meaningful when unique).
        nulls_not_distinct: bool,
        /// v2.29: CREATE INDEX CONCURRENTLY (PG19 IndexStmt.concurrent).
        concurrently: bool,
        /// v2.29: `ON ONLY table` — no child indexes are created on
        /// partitions (PG19 IndexStmt.relation kind ONLY).
        only: bool,
        /// v2.29: INCLUDE column names (PG19 IndexStmt.accessMethod
        /// includeAttribute list), in written order.
        include: Vec<String>,
        /// v2.31: `USING gist` — a catalog-only GiST index (no
        /// btree machinery rides on it in this engine).
        gist: bool,
        /// v2.44: the access method name as written ("btree" when
        /// no USING clause), for DefineIndex-time validation
        /// (INCLUDE support is method-dependent in PG19).
        method: String,
        /// v2.71: `WITH (...)` reloptions as written (bare names
        /// carry an empty value); exec validates and records them
        /// for pg_class.reloptions.
        reloptions: Vec<(String, String)>,
    },
    DropIndex {
        names: Vec<String>,
        if_exists: bool,
        /// v2.29: DROP INDEX CONCURRENTLY.
        concurrently: bool,
    },
    // --- v0.8: EXPLAIN (planned, never executed)
    // v1.03: `analyze` preserves the ANALYZE option; true means the inner
    // SELECT is executed once and actual row counts are rendered.
    // v1.08: `costs` preserves the COSTS option (default true, like
    // Postgres); false omits the `(rows=N)` estimate suffix from every
    // node line in the planning-only text renderer.
    // v1.45: `opts` carries the full PG19 option set, parsed and validated
    // per explain_state.c ParseExplainOptionList. Only analyze/costs affect
    // output today; the rest are accepted (or rejected exactly like PG19)
    // and stored for future versions.
    Explain {
        stmt: Box<Stmt>,
        analyze: bool,
        costs: bool,
        opts: ExplainOpts,
    },
    // --- v0.8: ANALYZE (statistics collection)
    Analyze {
        /// v2.17: zero (whole database) or more named tables, each
        /// with its optional ANALYZE column list (validated at exec:
        /// 42703 missing, 42701 duplicate, per PG19 vacuum.c).
        tables: Vec<(String, Vec<String>)>,
    },
    // --- v0.17: transaction characteristics / GUCs -------------------------
    /// `SET TRANSACTION mode [, ...]` — set characteristics of the
    /// current transaction (no-op with no transaction, like PG's
    /// WARNING-less path; we have no NOTICE channel).
    SetTransaction {
        level: Option<IsolationLevel>,
        read_only: Option<bool>,
        deferrable: Option<bool>,
        /// v1.07: `SET TRANSACTION SNAPSHOT 'snapshot-id'` — imported
        /// snapshot id (PG19 special syntax, not combinable with modes).
        snapshot: Option<String>,
    },
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION mode [, ...]` —
    /// defaults for subsequent transactions of this session.
    SetSessionCharacteristics {
        level: Option<IsolationLevel>,
        read_only: Option<bool>,
        deferrable: Option<bool>,
    },
    /// `SET name = value` / `SET name TO value` / `SET LOCAL ...` —
    /// session GUC. `local` is true for `SET LOCAL`, which is
    /// transaction-scoped: the value reverts at transaction end (PG19).
    Set {
        name: String,
        value: SetValue,
        local: bool,
    },
    /// `SHOW name`.
    Show {
        name: String,
    },
    /// `RESET name` / `RESET ALL`.
    Reset {
        name: String,
    },
    /// v0.74: `PREPARE name [(type, ...)] AS statement` (PG19) — a
    /// session-level named prepared statement; the inner statement may
    /// reference `$N` parameters bound by EXECUTE.
    Prepare {
        name: String,
        /// Declared parameter types (for arity checking at EXECUTE).
        types: Vec<String>,
        stmt: Box<Stmt>,
    },
    /// v0.74: `EXECUTE name [(expr, ...)]` (PG19) — run a statement
    /// created by SQL-level PREPARE with the argument values bound.
    Execute {
        name: String,
        args: Vec<Expr>,
    },
    /// v0.74: `DEALLOCATE name` / `DEALLOCATE ALL` (PG19).
    Deallocate {
        /// None = ALL.
        name: Option<String>,
    },
}

/// v2.01: which rows a MERGE WHEN clause applies to (PG19
/// MergeMatchKind).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMatchKind {
    /// `WHEN MATCHED` — a target row joined to a source row.
    Matched,
    /// `WHEN NOT MATCHED [BY TARGET]` — a source row with no target match.
    NotMatchedByTarget,
    /// `WHEN NOT MATCHED BY SOURCE` — a target row with no source match.
    NotMatchedBySource,
}

/// v2.01: the action of one MERGE WHEN clause (PG19 MergeWhenClause
/// commandType). The parser enforces PG's kind/action pairing:
/// Matched/NotMatchedBySource take Update/Delete/DoNothing;
/// NotMatchedByTarget takes Insert/DoNothing.
#[derive(Clone, Debug, PartialEq)]
pub enum MergeAction {
    Update {
        sets: Vec<(String, Expr)>,
    },
    Delete,
    Insert {
        /// Explicit `INSERT (col, ...)` list; None = positional.
        columns: Option<Vec<String>>,
        /// The single VALUES row's expressions; None = DEFAULT VALUES.
        values: Option<Vec<Expr>>,
        /// v2.28: `OVERRIDING {SYSTEM|USER} VALUE` on the action
        /// (None / b's' / b'u'); PG19 merge.c + nodeModifyTable apply
        /// the plain-INSERT identity rules to MERGE insert actions.
        overriding: Option<u8>,
    },
    DoNothing,
}

/// v2.01: one `WHEN ... [AND cond] THEN <action>` clause of a MERGE.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeWhen {
    pub kind: MergeMatchKind,
    pub condition: Option<Expr>,
    pub action: MergeAction,
}

/// v0.10: `INSERT ... ON CONFLICT ...`.
#[derive(Clone, Debug, PartialEq)]
pub struct OnConflict {
    pub arbiter: ConflictArbiter,
    pub action: ConflictAction,
}

/// v0.81: true for statements that change the catalog (DDL). The server
/// bumps `Engine::catalog_epoch` after one of these succeeds, which
/// invalidates every session's parsed-AST cache (PostgreSQL invalidates
/// its plan cache on catalog changes the same way).
impl Stmt {
    pub fn is_catalog_changing(&self) -> bool {
        matches!(
            self,
            Stmt::CreateTable { .. }
                | Stmt::CreateTableAs { .. }
                | Stmt::AlterTable { .. }
                | Stmt::DropTable { .. }
                | Stmt::CreateView { .. }
                | Stmt::DropView { .. }
                | Stmt::CreateSequence { .. }
                | Stmt::AlterSequence { .. }
                | Stmt::DropSequence { .. }
                | Stmt::CreateType { .. }
                | Stmt::DropType { .. }
                | Stmt::CreateCast { .. }
                | Stmt::CreateDomain { .. }
                | Stmt::AlterDomain { .. }
                | Stmt::DropDomain { .. }
                | Stmt::CreateCollation { .. }
                | Stmt::DropCollation { .. }
                | Stmt::AlterCollation { .. }
                | Stmt::CreateOperatorClass { .. }
                | Stmt::DropOperatorClass { .. }
                | Stmt::AlterOperatorClassSchema { .. }
                | Stmt::CreateOperatorFamily { .. }
                | Stmt::DropOperatorFamily { .. }
                | Stmt::AlterOperatorFamilyItems { .. }
                | Stmt::AlterFunction { .. }
                | Stmt::CreateIndex { .. }
                | Stmt::DropIndex { .. }
                | Stmt::CreateStatistics { .. }
                | Stmt::DropStatistics { .. }
                | Stmt::AlterStatistics { .. }
                | Stmt::CreateRole { .. }
                | Stmt::AlterRole { .. }
                | Stmt::DropRole { .. }
        )
    }
}

/// v1.99: one ON CONFLICT inference element (PG19 IndexElem in the
/// inference specification): a column name or an expression's source
/// text, with optional COLLATE / operator class. An unspecified
/// collation/opclass is a wildcard when matching cataloged indexes
/// (PG19 indxpath.c infer_arbiter_indexes).
#[derive(Clone, Debug, PartialEq)]
pub struct ArbiterElem {
    pub key: String,
    pub collate: Option<String>,
    pub opclass: Option<String>,
}

/// v0.10: conflict arbiter. `None` = no arbiter (`ON CONFLICT DO NOTHING`
/// catches any unique violation).
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictArbiter {
    None,
    Columns(Vec<ArbiterElem>),
    Constraint(String),
}

/// v0.10: `ON CONFLICT` action.
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictAction {
    DoNothing,
    /// v1.96: PG19 DO SELECT — behaves like DO NOTHING for writes;
    /// the WHERE is kept for privilege checks on referenced columns.
    /// `for_update` records a FOR UPDATE / FOR NO KEY UPDATE lock
    /// (which requires an updatable column, PG19).
    DoSelect {
        where_: Option<Expr>,
        for_update: bool,
        /// v1.99: the exact lock strength for EXPLAIN's
        /// `Conflict Resolution:` line (PG19 LockClauseStrength):
        /// 0 = none, 1 = FOR KEY SHARE, 2 = FOR SHARE,
        /// 3 = FOR NO KEY UPDATE, 4 = FOR UPDATE. `for_update` stays
        /// the (strength >= 3) summary the executor checks.
        strength: u8,
    },
    DoUpdate {
        sets: Vec<(String, Expr)>,
        where_: Option<Expr>,
    },
}

/// v0.10: `COPY` format options.
#[derive(Clone, Debug, PartialEq)]
pub struct CopyOptions {
    pub format: CopyFormat,
    pub delimiter: u8,
    pub null: String,
    /// v2.37: PG19 COPY HEADER: -1 = MATCH, 0 = off, 1 = on/true,
    /// n > 1 = skip n lines (FROM only).
    pub header_lines: i32,
    pub quote: u8,
    pub escape: u8,
    /// v2.37: FORCE_NOT_NULL column names / star (CSV FROM semantics).
    pub force_not_null: Vec<String>,
    pub force_not_null_all: bool,
    /// v2.37: FORCE_NULL column names / star (CSV FROM semantics).
    pub force_null: Vec<String>,
    pub force_null_all: bool,
    /// v2.37: FORCE_QUOTE column names / star (CSV TO semantics).
    pub force_quote: Vec<String>,
    pub force_quote_all: bool,
    /// v2.37: FORCE_ARRAY (JSON TO output wraps rows in an array).
    pub force_array: bool,
    /// v2.37: ON_ERROR value as written (stop/ignore/set_null),
    /// validated at parse; ingest soft-error semantics are not
    /// modeled (bad rows still abort the COPY).
    pub on_error: Option<String>,
    /// v2.37: force flags resolved to COPY column positions by the
    /// server (the parser knows names, not positions). Empty = unset.
    pub force_not_null_pos: Vec<bool>,
    pub force_null_pos: Vec<bool>,
    pub force_quote_pos: Vec<bool>,
}

/// v0.10: `COPY` data format (BINARY is not supported).
#[derive(Clone, Debug, PartialEq)]
pub enum CopyFormat {
    Text,
    Csv,
    /// v2.37: PG19 COPY FORMAT JSON (output only).
    Json,
}

impl Default for CopyOptions {
    fn default() -> Self {
        CopyOptions {
            format: CopyFormat::Text,
            delimiter: b'\t',
            null: "\\N".to_string(),
            header_lines: 0,
            quote: b'"',
            escape: b'"',
            force_not_null: Vec::new(),
            force_not_null_all: false,
            force_null: Vec::new(),
            force_null_all: false,
            force_quote: Vec::new(),
            force_quote_all: false,
            force_array: false,
            on_error: None,
            force_not_null_pos: Vec::new(),
            force_null_pos: Vec::new(),
            force_quote_pos: Vec::new(),
        }
    }
}

/// v0.17: value of a `SET name = value` statement.
#[derive(Clone, Debug, PartialEq)]
pub enum SetValue {
    /// `DEFAULT` — reset to the built-in default.
    Default,
    /// String literal, identifier, or number, as written (idents are
    /// already case-folded by the tokenizer).
    Str(String),
}

/// Transaction isolation level (v0.5). `READ UNCOMMITTED` is accepted and
/// treated as `READ COMMITTED`, like Postgres.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationLevel {
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl Stmt {
    /// Highest `$N` referenced anywhere in the statement (0 = no params).
    pub fn max_param(&self) -> usize {
        match self {
            Stmt::Insert {
                rows,
                select,
                on_conflict,
                returning,
                with,
                ..
            } => {
                let mut m = 0;
                for row in rows {
                    for v in row {
                        if let InsertValue::Param(n) = v {
                            m = m.max(*n as usize);
                        }
                    }
                }
                if let Some(sel) = select {
                    m = m.max(max_param_select(sel));
                }
                if let Some(oc) = on_conflict {
                    m = m.max(max_param_on_conflict(oc));
                }
                m = m.max(max_param_returning(returning));
                m = m.max(max_param_ctes(with));
                m
            }
            Stmt::Select(sel) => max_param_select(sel),
            Stmt::Explain { stmt, .. } => stmt.max_param(),
            Stmt::Update {
                sets,
                from,
                where_,
                returning,
                with,
                ..
            } => {
                let mut m = 0;
                for (_, e) in sets {
                    m = m.max(max_param_expr(e));
                }
                // v0.76: UPDATE ... FROM items may hold parameters
                // (derived tables, functions, VALUES).
                for f in from {
                    m = m.max(max_param_from(f));
                }
                if let Some(w) = where_ {
                    m = m.max(max_param_expr(w));
                }
                m = m.max(max_param_returning(returning));
                m = m.max(max_param_ctes(with));
                m
            }
            Stmt::Delete {
                using,
                where_,
                returning,
                with,
                ..
            } => {
                let mut m = 0;
                // v0.76: DELETE ... USING items may hold parameters.
                for f in using {
                    m = m.max(max_param_from(f));
                }
                if let Some(w) = where_ {
                    m = m.max(max_param_expr(w));
                }
                m = m.max(max_param_returning(returning));
                m = m.max(max_param_ctes(with));
                m
            }
            Stmt::Merge {
                source,
                on,
                whens,
                returning,
                with,
                ..
            } => {
                let mut m = max_param_expr(on);
                for f in source {
                    m = m.max(max_param_from(f));
                }
                for w in whens {
                    if let Some(c) = &w.condition {
                        m = m.max(max_param_expr(c));
                    }
                    match &w.action {
                        MergeAction::Update { sets } => {
                            for (_, e) in sets {
                                m = m.max(max_param_expr(e));
                            }
                        }
                        MergeAction::Insert { values, .. } => {
                            if let Some(vs) = values {
                                for e in vs {
                                    m = m.max(max_param_expr(e));
                                }
                            }
                        }
                        MergeAction::Delete | MergeAction::DoNothing => {}
                    }
                }
                m = m.max(max_param_returning(returning));
                m = m.max(max_param_ctes(with));
                m
            }
            _ => 0,
        }
    }
}

/// v0.10: params inside CTE definitions.
pub(crate) fn max_param_ctes(ctes: &[CteDef]) -> usize {
    let mut m = 0;
    for c in ctes {
        match &c.body {
            CteBody::Simple(s) => m = m.max(max_param_select(s)),
            CteBody::Union { left, right, .. } => {
                m = m.max(max_param_select(left).max(max_param_select(right)));
            }
            // v1.39: params inside a data-modifying CTE body.
            CteBody::Dml(stmt) => m = m.max(stmt.max_param()),
        }
    }
    m
}

/// v0.10: params inside `ON CONFLICT ... DO UPDATE`.
pub(crate) fn max_param_on_conflict(oc: &OnConflict) -> usize {
    match &oc.action {
        ConflictAction::DoNothing => 0,
        ConflictAction::DoSelect { where_, .. } => match where_ {
            Some(w) => max_param_expr(w),
            None => 0,
        },
        ConflictAction::DoUpdate { sets, where_ } => {
            let mut m = 0;
            for (_, e) in sets {
                m = m.max(max_param_expr(e));
            }
            if let Some(w) = where_ {
                m = m.max(max_param_expr(w));
            }
            m
        }
    }
}

/// v0.10: params inside `RETURNING`.
pub(crate) fn max_param_returning(items: &[SelectItem]) -> usize {
    let mut m = 0;
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            m = m.max(max_param_expr(expr));
        }
    }
    m
}

pub(crate) fn max_param_select(s: &SelectStmt) -> usize {
    let mut m = max_param_ctes(&s.with);
    for item in &s.items {
        match item {
            SelectItem::Expr { expr, .. } => m = m.max(max_param_expr(expr)),
            _ => {}
        }
    }
    for f in &s.from {
        m = m.max(max_param_from(f));
    }
    if let Some(e) = &s.where_ {
        m = m.max(max_param_expr(e));
    }
    for e in s.group_by.iter().flatten() {
        m = m.max(max_param_expr(e));
    }
    if let Some(e) = &s.having {
        m = m.max(max_param_expr(e));
    }
    for o in &s.order_by {
        m = m.max(max_param_expr(&o.expr));
    }
    m
}

pub(crate) fn max_param_from(f: &FromItem) -> usize {
    match f {
        FromItem::Table { .. } => 0,
        FromItem::Derived { sub, .. } => max_param_select(sub),
        // v0.32: table-function args may hold $n parameters.
        // v1.89: JSON_TABLE DEFAULT-behavior expressions may too.
        FromItem::Function {
            args,
            json_table,
            rows_from,
            ..
        } => {
            let mut m = args.iter().map(max_param_expr).max().unwrap_or(0);
            // v2.13: ROWS FROM parts carry their own argument lists.
            for part in rows_from {
                m = m.max(part.args.iter().map(max_param_expr).max().unwrap_or(0));
            }
            if let Some(spec) = json_table {
                fn cols_max(cols: &[JtColumn], m: &mut usize) {
                    for c in cols {
                        match c {
                            JtColumn::Regular {
                                on_empty, on_error, ..
                            } => {
                                *m = (*m).max(max_param_expr(&on_empty.expr));
                                *m = (*m).max(max_param_expr(&on_error.expr));
                            }
                            JtColumn::Exists { on_error, .. } => {
                                *m = (*m).max(max_param_expr(&on_error.expr));
                            }
                            JtColumn::Nested { columns, .. } => cols_max(columns, m),
                            JtColumn::Ordinality { .. } => {}
                        }
                    }
                }
                cols_max(&spec.columns, &mut m);
            }
            m
        }
        FromItem::Values { rows, .. } => rows
            .iter()
            .flat_map(|r| r.iter())
            .map(max_param_expr)
            .max()
            .unwrap_or(0),
        FromItem::Join {
            left, right, on, ..
        } => {
            let mut m = max_param_from(left).max(max_param_from(right));
            if let Some(e) = on {
                m = m.max(max_param_expr(e));
            }
            m
        }
    }
}

/// v2.39: highest `$n` inside a window frame's offset expressions.
pub(crate) fn max_param_frame(f: &WindowFrame) -> usize {
    let bound = |b: &FrameBound| match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => max_param_expr(e),
        _ => 0,
    };
    match f {
        WindowFrame::Default => 0,
        WindowFrame::Rows { start, end }
        | WindowFrame::Range { start, end }
        | WindowFrame::Groups { start, end } => bound(start).max(bound(end)),
    }
}

pub(crate) fn max_param_expr(e: &Expr) -> usize {
    match e {
        // v0.95: named args are transparent to inspection.
        Expr::NamedArg { expr, .. } => max_param_expr(expr),
        Expr::Param(n) => *n as usize,
        Expr::Column { .. }
        | Expr::ResolvedCol { .. }
        | Expr::WholeRow { .. }
        | Expr::CurrentOf(_)
        | Expr::Literal(_) => 0,
        Expr::Arith { left, right, .. } | Expr::And(left, right) | Expr::Or(left, right) => {
            max_param_expr(left).max(max_param_expr(right))
        }
        Expr::Concat(a, b) => max_param_expr(a).max(max_param_expr(b)),
        Expr::JsonOp { left, right, .. } => max_param_expr(left).max(max_param_expr(right)),
        Expr::Cmp { left, right, .. } => max_param_expr(left).max(max_param_expr(right)),
        // v0.81: composite expressions recurse into their operands.
        Expr::CastNamed { expr, .. } | Expr::FieldAccess { expr, .. } => max_param_expr(expr),
        // v2.21: COLLATE / COLLATION FOR are transparent wrappers.
        Expr::Collate { expr, .. } | Expr::CollationFor { expr } => max_param_expr(expr),
        // v1.86: AT TIME ZONE.
        Expr::AtTimeZone { expr, zone } => {
            let z = zone.as_deref().map(max_param_expr).unwrap_or(0);
            max_param_expr(expr).max(z)
        }
        Expr::Row(elems) => elems.iter().map(max_param_expr).max().unwrap_or(0),
        // v0.79: array expressions recurse into their operands.
        Expr::ArrayCtor { elems, .. } => elems.iter().map(max_param_expr).max().unwrap_or(0),
        Expr::Subscript { array, indices } => {
            max_param_expr(array).max(indices.iter().map(max_param_expr).max().unwrap_or(0))
        }
        Expr::Slice { array, bounds } => bounds.iter().fold(max_param_expr(array), |m, (l, u)| {
            m.max(l.as_ref().map(|l| max_param_expr(l)).unwrap_or(0))
                .max(u.as_ref().map(|u| max_param_expr(u)).unwrap_or(0))
        }),
        Expr::Like { expr, pattern, .. } => max_param_expr(expr).max(max_param_expr(pattern)),
        // v0.68: regex match, like LIKE.
        Expr::Regex { expr, pattern, .. } => max_param_expr(expr).max(max_param_expr(pattern)),
        Expr::Between {
            expr, low, high, ..
        } => max_param_expr(expr)
            .max(max_param_expr(low))
            .max(max_param_expr(high)),
        Expr::Cast { expr, .. }
        | Expr::Not(expr)
        | Expr::BitNot(expr)
        | Expr::Neg(expr)
        | Expr::IsNull { expr, .. } => max_param_expr(expr),
        // v0.55: CASE — max over every arm.
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            let mut m = operand.as_deref().map(max_param_expr).unwrap_or(0);
            for (k, r) in whens {
                m = m.max(max_param_expr(k)).max(max_param_expr(r));
            }
            if let Some(e) = else_ {
                m = m.max(max_param_expr(e));
            }
            m
        }
        Expr::IsBool { expr, .. } => max_param_expr(expr),
        Expr::IsDistinctFrom { left, right, .. } => max_param_expr(left).max(max_param_expr(right)),
        Expr::Func { args, .. } => args.iter().map(max_param_expr).max().unwrap_or(0),
        Expr::Extract { from, .. } => max_param_expr(from),
        Expr::Agg { arg, arg2, .. } => arg
            .as_deref()
            .map(max_param_expr)
            .unwrap_or(0)
            .max(arg2.as_deref().map(max_param_expr).unwrap_or(0)),
        // v1.30: ordered-set aggregate — params may hide in direct
        // args, the WITHIN GROUP sort keys, or the FILTER.
        Expr::WithinGroup {
            direct_args,
            within_order_by,
            filter,
            ..
        } => direct_args
            .iter()
            .map(max_param_expr)
            .chain(within_order_by.iter().map(|o| max_param_expr(&o.expr)))
            .chain(filter.as_deref().map(max_param_expr))
            .max()
            .unwrap_or(0),
        Expr::ScalarSub(s) => max_param_select(s),
        Expr::JsonArraySubq { query, .. } => max_param_select(query),
        Expr::ArraySubquery(s) => max_param_select(s),
        Expr::InSub { expr, sub, .. } => max_param_expr(expr).max(max_param_select(sub)),
        // v0.87: quantified comparison and user operator.
        Expr::Quantified { left, sub, .. } => max_param_expr(left).max(max_param_select(sub)),
        Expr::UserOp { left, right, .. } => max_param_expr(left).max(max_param_expr(right)),
        Expr::Exists { sub, .. } => max_param_select(sub),
        // v0.10: window functions.
        Expr::Window {
            args,
            partition_by,
            order_by,
            frame,
            ..
        } => args
            .iter()
            .map(max_param_expr)
            .max()
            .unwrap_or(0)
            .max(partition_by.iter().map(max_param_expr).max().unwrap_or(0))
            .max(
                order_by
                    .iter()
                    .map(|o| max_param_expr(&o.expr))
                    .max()
                    .unwrap_or(0),
            )
            // v2.39: frame offset expressions may carry params too
            // (e.g. `(SELECT $1) PRECEDING` via the offset subquery).
            .max(max_param_frame(frame)),
    }
}

/// Parse a single statement. A single trailing semicolon is stripped.
pub fn parse_statement(input: &str) -> Result<Stmt, SqlError> {
    let mut text = input.trim();
    if let Some(stripped) = text.strip_suffix(';') {
        text = stripped.trim_end();
    }
    // v0.9: CREATE VIEW needs the raw query text for the catalog, so it is
    // split off before tokenizing (tokens carry no spans).
    if let Some(view_stmt) = try_split_create_view(text) {
        return view_stmt;
    }
    parse_statement_inner(text)
}

/// Keywords that can never be a bare (AS-less) alias or table alias.
/// (A wordier list than Postgres needs, but it keeps the grammar
/// unambiguous without much fuss.)
pub(crate) fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "all"
            | "and"
            | "as"
            | "asc"
            | "begin"
            | "between" // v0.7
            | "by"
            | "cast" // v0.7
            | "checkpoint"
            | "close" // v0.16: cursors
            | "commit"
            | "create"
            | "cross"
            | "declare" // v0.16: cursors
            | "delete"
            | "desc"
            | "distinct"
            | "drop"
            | "end"
            | "except" // v0.44: set operations
            | "exists"
            | "fetch" // v0.16: cursors
            | "for"
            | "from"
            | "full" // v0.20.1: RIGHT/FULL JOIN (was eaten as a table alias)
            | "group"
            | "having"
            | "ilike" // v0.7
            | "in"
            | "inner"
            | "insert"
            | "into"
            | "intersect" // v0.44: set operations
            | "is"
            | "isolation"
            | "join"
            | "left"
            | "level"
            | "like" // v0.7
            | "limit"
            | "move" // v0.16: cursors
            | "not"
            | "null"
            | "nulls" // v0.7
            | "offset"
            | "on"
            | "or"
            | "order"
            | "outer"
            | "read"
            | "release"
            | "repeatable"
            | "returning" // v0.10: RETURNING clause
            | "right" // v0.20.1: RIGHT JOIN (was eaten as a table alias)
            | "rollback"
            | "savepoint"
            | "select"
            | "serializable"
            | "set"
            | "table"
            | "to"
            | "transaction"
            | "uncommitted"
            | "committed"
            | "union" // v0.10: recursive CTEs
            | "update"
            | "vacuum"
            | "values"
            | "verbose"
            | "where"
            | "using" // v0.20: JOIN ... USING
            | "natural" // v0.20: NATURAL JOIN
            | "with" // v1.99: fully reserved in PG19 — as a bare alias it
                     // swallowed the trailing WITH [NO] DATA of CREATE
                     // TABLE AS / CREATE MATERIALIZED VIEW, making the
                     // explicit WITH DATA form a 42601
    )
}

/// v0.10: output column count of a SELECT, when statically known
/// (`SELECT *` makes it unknown).
pub(crate) fn cte_width(s: &SelectStmt) -> Option<usize> {
    let mut n = 0;
    for item in &s.items {
        match item {
            SelectItem::Expr { .. } => n += 1,
            SelectItem::All | SelectItem::AllOf(_) | SelectItem::CompositeStar(_) => return None,
        }
    }
    Some(n)
}

/// v0.10: the parsed contents of `OVER (...)`, before conversion into
/// `Expr::Window`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WindowSpec {
    pub(crate) partition_by: Vec<Expr>,
    pub(crate) order_by: Vec<OrderTerm>,
    pub(crate) frame: WindowFrame,
    /// v1.31: PG19 `opt_window_exclusion_clause`.
    pub(crate) exclusion: FrameExclusion,
    /// v2.39: the referenced existing window name (`OVER (w ...)` /
    /// a WINDOW definition `w2 AS (w1 ...)`), if any. Resolved by
    /// merging before the spec reaches an `Expr::Window`.
    pub(crate) ref_name: Option<String>,
    /// v2.39: true for the bare `OVER w` form (no parentheses).
    pub(crate) bare_ref: bool,
    /// v2.39: true when an explicit frame clause was written.
    pub(crate) frame_specified: bool,
}

impl WindowSpec {
    /// v2.39: an empty inline spec (the bare `OVER w` partial spec
    /// before merging).
    pub(crate) fn empty() -> WindowSpec {
        WindowSpec {
            partition_by: Vec::new(),
            order_by: Vec::new(),
            frame: WindowFrame::Default,
            exclusion: FrameExclusion::NoOthers,
            ref_name: None,
            bare_ref: false,
            frame_specified: false,
        }
    }
}

/// v2.39: one resolved entry of a query's `WINDOW name AS (spec)`
/// clause (PG19 `window_definition`). Definitions are resolved in
/// order — a definition may reference an earlier one — before any
/// `OVER` reference in the statement is merged against them.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedWindow {
    pub name: String,
    pub(crate) spec: WindowSpec,
}

/// v0.88: render a token slice back to SQL-ish source text, for stored
/// index expressions / partial-index predicates (catalog fidelity
/// only — never re-parsed for evaluation). Spacing is canonical, not
/// verbatim: `a * a`, `id1 % 1000 = 1`.
pub(crate) fn tokens_to_sql(toks: &[Token]) -> String {
    fn text(t: &Token) -> String {
        match t {
            Token::Ident(s) => s.clone(),
            Token::QIdent(s) => format!("\"{}\"", s.replace('"', "\"\"")),
            Token::Number(s) => s.clone(),
            Token::Str(s) => format!("'{}'", s.replace('\'', "''")),
            // v1.39: render a bit-string literal back in `x'...'` form
            // (catalog fidelity only).
            Token::BitStr(marker, s) => format!("{}'{}'", marker, s),
            Token::UStr(s) => format!("U&'{}'", s.replace('\'', "''")),
            Token::UIdent(s) => format!("U&\"{}\"", s.replace('"', "\"\"")),
            Token::Param(n) => format!("${}", n),
            Token::Op(s) => s.clone(),
            Token::LParen => "(".to_string(),
            Token::RParen => ")".to_string(),
            Token::LBracket => "[".to_string(),
            Token::RBracket => "]".to_string(),
            Token::Colon => ":".to_string(),
            Token::Comma => ",".to_string(),
            Token::Semi => ";".to_string(),
            Token::Star => "*".to_string(),
            Token::Plus => "+".to_string(),
            Token::Minus => "-".to_string(),
            Token::Slash => "/".to_string(),
            Token::Percent => "%".to_string(),
            Token::Eq => "=".to_string(),
            Token::FatArrow => "=>".to_string(),
            // v1.82: JSON operators render back to their source text.
            Token::Arrow => "->".to_string(),
            Token::ArrowText => "->>".to_string(),
            Token::HashArrow => "#>".to_string(),
            Token::HashArrowText => "#>>".to_string(),
            Token::HashMinus => "#-".to_string(),
            // v1.83: jsonb operators render back to their source text.
            Token::AtGt => "@>".to_string(),
            Token::AtQuestion => "@?".to_string(),
            Token::AtAt => "@@".to_string(),
            Token::LtAt => "<@".to_string(),
            Token::Question => "?".to_string(),
            Token::QuestionPipe => "?|".to_string(),
            Token::QuestionAmp => "?&".to_string(),
            Token::Dot => ".".to_string(),
            Token::Lt => "<".to_string(),
            Token::Gt => ">".to_string(),
            Token::LtEq => "<=".to_string(),
            Token::GtEq => ">=".to_string(),
            Token::Neq => "<>".to_string(),
            Token::ColonColon => "::".to_string(),
            Token::PipePipe => "||".to_string(),
            Token::Pipe => "|".to_string(),
            Token::Amp => "&".to_string(),
            Token::AmpAmp => "&&".to_string(),
            Token::AmpLt => "&<".to_string(),
            Token::AmpGt => "&>".to_string(),
            Token::DashPipeDash => "-|-".to_string(),
            // v1.94: text-search phrase operator / NOT prefix.
            Token::PhraseOp(1) => "<->".to_string(),
            Token::PhraseOp(n) => format!("<{}>", n),
            Token::Bang => "!".to_string(),
            Token::BangBang => "!!".to_string(),
            Token::Hash => "#".to_string(),
            Token::Tilde => "~".to_string(),
            Token::TildeStar => "~*".to_string(),
            Token::BangTilde => "!~".to_string(),
            Token::BangTildeStar => "!~*".to_string(),
            Token::Shl => "<<".to_string(),
            Token::Shr => ">>".to_string(),
            Token::At => "@".to_string(),
            Token::PipeSlash => "|/".to_string(),
            Token::PipePipeSlash => "||/".to_string(),
            Token::Caret => "^".to_string(),
            Token::StarEq => "*=".to_string(),
            Token::EOF => String::new(),
        }
    }
    /// No space before these (closers and infix punctuation).
    fn no_space_before(t: &Token) -> bool {
        matches!(
            t,
            Token::RParen
                | Token::Comma
                | Token::Semi
                | Token::Dot
                | Token::RBracket
                | Token::ColonColon
                | Token::EOF
        )
    }
    /// No space after these (openers and prefix punctuation).
    fn no_space_after(t: &Token) -> bool {
        matches!(
            t,
            Token::LParen | Token::LBracket | Token::Dot | Token::ColonColon | Token::At
        )
    }
    let mut out = String::new();
    let mut prev: Option<&Token> = None;
    for t in toks {
        if let Token::EOF = t {
            break;
        }
        if !out.is_empty() && !no_space_before(t) && !prev.is_some_and(no_space_after) {
            out.push(' ');
        }
        out.push_str(&text(t));
        prev = Some(t);
    }
    out
}
