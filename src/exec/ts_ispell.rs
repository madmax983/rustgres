//! Ispell/Hunspell dictionary engine for text search.
//!
//! A pure-Rust port of PostgreSQL's Ispell dictionary, grounded in the
//! PG19 sources:
//!
//! * `src/backend/tsearch/dict_ispell.c` — `dispell_init` /
//!   `dispell_lexize`. Note that `dispell_lexize` lowercases the input
//!   token with `str_tolower` before calling `NINormalizeWord`;
//!   [`IspellDict::lexize`] does the same.
//! * `src/backend/tsearch/spell.c` — `NIImportDictionary`,
//!   `NIImportAffixes` (old ispell format), `NIImportOOAffixes`
//!   (MySpell/Hunspell format), `NISortDictionary`, `NISortAffixes`,
//!   `FindWord`, `CheckAffix`, `NormalizeSubWord`, `SplitToVariants`
//!   and `NINormalizeWord`.
//! * `src/backend/tsearch/regis.c` — the fast regex subset (`RS_isRegis`,
//!   `RS_compile`, `RS_execute`) used for affix conditions that consist
//!   only of literal characters and `[...]` / `[^...]` classes. Any
//!   other condition is compiled by PG as a full regex (`mask || '$'`
//!   for suffixes, `'^' || mask` for prefixes); this port implements
//!   the small regex subset the sample dictionaries exercise
//!   (`.`, classes, `*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}`).
//! * `src/include/tsearch/dicts/spell.h` — the `FF_*` flag bits and
//!   the `FlagMode` enum (`FM_CHAR` / `FM_LONG` / `FM_NUM`).
//!
//! Only the sample dictionaries shipped with the PG regression tests
//! are embedded (in `ts_data/`, copied verbatim from
//! `src/backend/tsearch/dicts/` in the PG19 tree). [`IspellDict::load`]
//! resolves base names exactly as `get_tsearch_config_filename` would
//! resolve them inside `tsearch_data`, restricted to those files.
//!
//! Behavioural notes ported from `spell.c`:
//!
//! * Dictionary words are lowercased at import; affix flags are
//!   case-sensitive and are *not* lowercased (`NIImportDictionary`).
//!   Affix `find`/`repl`/`mask` strings *are* lowercased
//!   (`NIImportOOAffixes` / old-format parsing works on the lowercased
//!   line in `NIImportAffixes`).
//! * A trailing `\` in a `.dict` line is an ordinary flag character
//!   (e.g. `ball/SZ\` carries flags `S`, `Z`, `\`); `tsearch_readline`
//!   has no line-continuation handling.
//! * `addToResult` in `NormalizeSubWord` deduplicates only against
//!   the immediately preceding result, so non-consecutive duplicates
//!   survive — this is why `footballklubber` yields `klubber` twice.
//! * Compound splitting (`SplitToVariants`) is ported faithfully,
//!   including its "search for a longer word at the same point"
//!   recursion and the compound-affix (epenthesis) path through
//!   `CheckCompoundAffixes`.

use std::collections::{BTreeMap, HashMap};

// ---------------------------------------------------------------------------
// Flag bits (spell.h). FF_COMPOUNDFLAG is the union of BEGIN/MIDDLE/LAST.
// ---------------------------------------------------------------------------

/// `FF_COMPOUNDONLY` (spell.h): word may only appear inside a compound.
const FF_COMPOUNDONLY: u32 = 0x01;
/// `FF_COMPOUNDBEGIN` (spell.h).
const FF_COMPOUNDBEGIN: u32 = 0x02;
/// `FF_COMPOUNDMIDDLE` (spell.h).
const FF_COMPOUNDMIDDLE: u32 = 0x04;
/// `FF_COMPOUNDLAST` (spell.h).
const FF_COMPOUNDLAST: u32 = 0x08;
/// `FF_COMPOUNDFLAG` (spell.h): BEGIN | MIDDLE | LAST.
const FF_COMPOUNDFLAG: u32 = FF_COMPOUNDBEGIN | FF_COMPOUNDMIDDLE | FF_COMPOUNDLAST;
/// `FF_COMPOUNDFLAGMASK` (spell.h).
const FF_COMPOUNDFLAGMASK: u32 = 0x0f;
/// `FF_COMPOUNDPERMITFLAG` (spell.h, affix side).
const FF_COMPOUNDPERMITFLAG: u32 = 0x10;
/// `FF_COMPOUNDFORBIDFLAG` (spell.h, affix side).
const FF_COMPOUNDFORBIDFLAG: u32 = 0x20;
/// `FF_CROSSPRODUCT` (spell.h, affix side).
const FF_CROSSPRODUCT: u32 = 0x40;

/// `MAXNORMLEN` (spell.c): words longer than this are never normalized.
const MAXNORMLEN: usize = 256;
/// `MAX_NORM` (spell.c): cap on the number of forms per (sub)word.
const MAX_NORM: usize = 1024;
/// `FLAGNUM_MAXSIZE` (spell.h).
const FLAGNUM_MAXSIZE: i64 = 1 << 16;

// ---------------------------------------------------------------------------
// Embedded sample data (src/backend/tsearch/dicts/ in PG19).
// ---------------------------------------------------------------------------

const ISPELL_DICT: &str = include_str!("ts_data/ispell_sample.dict");
const ISPELL_AFFIX: &str = include_str!("ts_data/ispell_sample.affix");
const HUNSPELL_AFFIX: &str = include_str!("ts_data/hunspell_sample.affix");
const HUNSPELL_LONG_DICT: &str = include_str!("ts_data/hunspell_sample_long.dict");
const HUNSPELL_LONG_AFFIX: &str = include_str!("ts_data/hunspell_sample_long.affix");
const HUNSPELL_NUM_DICT: &str = include_str!("ts_data/hunspell_sample_num.dict");
const HUNSPELL_NUM_AFFIX: &str = include_str!("ts_data/hunspell_sample_num.affix");

/// Raw `.dict` file contents for a base name, as PG resolves
/// `<name>.dict` in `tsearch_data`. `hunspell_sample` has no dict of
/// its own — it reuses `ispell_sample.dict` (see tsdicts.sql).
fn dict_source(name: &str) -> Option<&'static str> {
    match name {
        "ispell_sample" => Some(ISPELL_DICT),
        "hunspell_sample_long" => Some(HUNSPELL_LONG_DICT),
        "hunspell_sample_num" => Some(HUNSPELL_NUM_DICT),
        _ => None,
    }
}

/// Raw `.affix` file contents for a base name (`<name>.affix`).
fn affix_source(name: &str) -> Option<&'static str> {
    match name {
        "ispell_sample" => Some(ISPELL_AFFIX),
        "hunspell_sample" => Some(HUNSPELL_AFFIX),
        "hunspell_sample_long" => Some(HUNSPELL_LONG_AFFIX),
        "hunspell_sample_num" => Some(HUNSPELL_NUM_AFFIX),
        _ => None,
    }
}

/// True when `name` is a known tsearch data base name (dict or affix).
pub(crate) fn ispell_file_known(name: &str) -> bool {
    dict_source(name).is_some() || affix_source(name).is_some()
}

// ---------------------------------------------------------------------------
// Flag modes and flag-set tokenization (spell.c getNextFlagFromString).
// ---------------------------------------------------------------------------

/// `FlagMode` from spell.h.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FlagMode {
    /// One character per flag.
    Char,
    /// Two characters per flag.
    Long,
    /// Decimal numbers, comma separated in sets.
    Num,
}

/// Split a flag-set string into individual flag tokens, following
/// `getNextFlagFromString` (spell.c). Returns `Err(message)` with PG's
/// exact error text on malformed input; `remaining` in the messages is
/// the not-yet-consumed tail of `set`, as in the C code.
fn split_flag_set(mode: FlagMode, set: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    match mode {
        FlagMode::Char => {
            for c in set.chars() {
                out.push(c.to_string());
            }
        }
        FlagMode::Long => {
            let chars: Vec<char> = set.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                if chars.len() - i < 2 {
                    let rest: String = chars[i..].iter().collect();
                    return Err(format!(
                        "invalid affix flag \"{rest}\" with \"long\" flag value"
                    ));
                }
                out.push(chars[i..i + 2].iter().collect());
                i += 2;
            }
        }
        FlagMode::Num => {
            let chars: Vec<char> = set.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                // strtol() at chars[i..]
                let rest: String = chars[i..].iter().collect();
                let (value, consumed) = parse_strtol(&chars[i..]);
                let Some((value, consumed)) = value.map(|v| (v, consumed)) else {
                    return Err(format!("invalid affix flag \"{rest}\""));
                };
                if value < 0 || value > FLAGNUM_MAXSIZE {
                    return Err(format!("affix flag \"{rest}\" is out of range"));
                }
                out.push(value.to_string());
                i += consumed;
                // Scan separators exactly as getNextFlagFromString does:
                // digits may only follow a comma, at most one comma,
                // other characters must be spaces.
                let mut met_comma = false;
                while i < chars.len() {
                    let c = chars[i];
                    if c.is_ascii_digit() {
                        if !met_comma {
                            let tail: String = chars[i..].iter().collect();
                            return Err(format!("invalid affix flag \"{tail}\""));
                        }
                        break;
                    } else if c == ',' {
                        if met_comma {
                            let tail: String = chars[i..].iter().collect();
                            return Err(format!("invalid affix flag \"{tail}\""));
                        }
                        met_comma = true;
                    } else if !c.is_whitespace() {
                        let tail: String = chars[i..].iter().collect();
                        return Err(format!("invalid character in affix flag \"{tail}\""));
                    }
                    i += 1;
                }
                let _ = rest;
            }
        }
    }
    Ok(out)
}

/// Minimal `strtol(s, &end, 10)`: skips leading whitespace and an
/// optional sign, then consumes ASCII digits. Returns the value and
/// the number of characters consumed (including skipped whitespace /
/// sign), or `None` when no digits are present (PG checks
/// `s == end` and reports "invalid affix flag").
fn parse_strtol(chars: &[char]) -> (Option<i64>, usize) {
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let mut neg = false;
    if i < chars.len() && (chars[i] == '+' || chars[i] == '-') {
        neg = chars[i] == '-';
        i += 1;
    }
    let digits_start = i;
    let mut value: i64 = 0;
    let mut overflow = false;
    while i < chars.len() && chars[i].is_ascii_digit() {
        let d = chars[i] as i64 - '0' as i64;
        match value.checked_mul(10).and_then(|v| v.checked_add(d)) {
            Some(v) => value = v,
            None => overflow = true,
        }
        i += 1;
    }
    if i == digits_start {
        return (None, 0);
    }
    if overflow {
        // PG: errno == ERANGE also reports "invalid affix flag".
        return (None, 0);
    }
    (Some(if neg { -value } else { value }), i)
}

// ---------------------------------------------------------------------------
// Affix conditions: regis subset (regis.c) plus a small regex engine.
// ---------------------------------------------------------------------------

/// One regis node: a character class matched against a single
/// character. `neg == false` is `RSF_ONEOF`, `true` is `RSF_NONEOF`.
#[derive(Clone, Debug)]
struct RegisNode {
    neg: bool,
    chars: Vec<char>,
}

/// Whether `mask` is in the regis subset (`RS_isRegis`, regis.c):
/// a sequence of alphabetic characters and `[...]` / `[^...]`
/// classes containing only alphabetic characters.
fn is_regis(mask: &str) -> bool {
    #[derive(PartialEq)]
    enum St {
        Wait,
        OneOf,
        OneOfIn,
        NoneOf,
    }
    let mut state = St::Wait;
    for c in mask.chars() {
        match state {
            St::Wait => {
                if c.is_alphabetic() {
                    // okay
                } else if c == '[' {
                    state = St::OneOf;
                } else {
                    return false;
                }
            }
            St::OneOf => {
                if c == '^' {
                    state = St::NoneOf;
                } else if c.is_alphabetic() {
                    state = St::OneOfIn;
                } else {
                    return false;
                }
            }
            St::OneOfIn | St::NoneOf => {
                if c.is_alphabetic() {
                    // okay
                } else if c == ']' {
                    state = St::Wait;
                } else {
                    return false;
                }
            }
        }
    }
    state == St::Wait
}

/// Compile a regis mask (`RS_compile`, regis.c). Caller must have
/// checked [`is_regis`].
fn compile_regis(mask: &str) -> Vec<RegisNode> {
    let chars: Vec<char> = mask.chars().collect();
    let mut nodes = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            i += 1;
            let mut neg = false;
            if i < chars.len() && chars[i] == '^' {
                neg = true;
                i += 1;
            }
            let mut set = Vec::new();
            while i < chars.len() && chars[i] != ']' {
                set.push(chars[i]);
                i += 1;
            }
            i += 1; // ']'
            nodes.push(RegisNode { neg, chars: set });
        } else {
            nodes.push(RegisNode {
                neg: false,
                chars: vec![chars[i]],
            });
            i += 1;
        }
    }
    nodes
}

/// `RS_execute` (regis.c): for suffix affixes the last `nchar`
/// characters of `word` are tested; for prefix affixes the first.
fn regis_execute(nodes: &[RegisNode], word: &[char], issuffix: bool) -> bool {
    if word.len() < nodes.len() {
        return false;
    }
    let start = if issuffix {
        word.len() - nodes.len()
    } else {
        0
    };
    for (k, node) in nodes.iter().enumerate() {
        let present = node.chars.contains(&word[start + k]);
        if node.neg {
            if present {
                return false;
            }
        } else if !present {
            return false;
        }
    }
    true
}

/// A single regex atom with a repetition range (see module docs).
#[derive(Clone, Debug)]
enum AtomKind {
    Ch(char),
    Any,
    Class {
        neg: bool,
        ranges: Vec<(char, char)>,
    },
}

#[derive(Clone, Debug)]
struct RegexAtom {
    kind: AtomKind,
    min: usize,
    max: Option<usize>, // None = unbounded
}

impl RegexAtom {
    fn matches(&self, c: char) -> bool {
        match &self.kind {
            AtomKind::Ch(want) => *want == c,
            AtomKind::Any => true,
            AtomKind::Class { neg, ranges } => {
                let inside = ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi);
                inside != *neg
            }
        }
    }
}

/// Parse the small regex dialect PG conditions can use beyond the
/// regis subset. Unknown constructs degrade to literal characters
/// rather than panicking (PG would raise "invalid regular
/// expression"; the sample files never do).
fn parse_regex(mask: &str) -> Vec<RegexAtom> {
    let chars: Vec<char> = mask.chars().collect();
    let mut atoms: Vec<RegexAtom> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let kind = match chars[i] {
            '.' => {
                i += 1;
                AtomKind::Any
            }
            '[' => {
                i += 1;
                let mut neg = false;
                if i < chars.len() && chars[i] == '^' {
                    neg = true;
                    i += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                while i < chars.len() && (chars[i] != ']' || first) {
                    first = false;
                    let lo = chars[i];
                    if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] != ']' {
                        ranges.push((lo, chars[i + 2]));
                        i += 3;
                    } else {
                        ranges.push((lo, lo));
                        i += 1;
                    }
                }
                i += 1; // ']' (if present)
                AtomKind::Class { neg, ranges }
            }
            '\\' if i + 1 < chars.len() => {
                let c = chars[i + 1];
                i += 2;
                AtomKind::Ch(c)
            }
            c => {
                i += 1;
                AtomKind::Ch(c)
            }
        };
        // Optional quantifier.
        let (mut min, mut max) = (1usize, Some(1usize));
        if i < chars.len() {
            match chars[i] {
                '*' => {
                    min = 0;
                    max = None;
                    i += 1;
                }
                '+' => {
                    min = 1;
                    max = None;
                    i += 1;
                }
                '?' => {
                    min = 0;
                    max = Some(1);
                    i += 1;
                }
                '{' => {
                    // Try {n}, {n,}, {n,m}; on failure '{' is literal
                    // (handled by reparsing it as an atom next round —
                    // but that would lose this atom's quantifier, so
                    // only consume on success).
                    let mut j = i + 1;
                    let mut lo_s = String::new();
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        lo_s.push(chars[j]);
                        j += 1;
                    }
                    if !lo_s.is_empty() && j < chars.len() && chars[j] == '}' {
                        min = lo_s.parse().unwrap_or(1);
                        max = Some(min);
                        i = j + 1;
                    } else if !lo_s.is_empty() && j < chars.len() && chars[j] == ',' {
                        j += 1;
                        let mut hi_s = String::new();
                        while j < chars.len() && chars[j].is_ascii_digit() {
                            hi_s.push(chars[j]);
                            j += 1;
                        }
                        if j < chars.len() && chars[j] == '}' {
                            min = lo_s.parse().unwrap_or(1);
                            max = if hi_s.is_empty() {
                                None
                            } else {
                                hi_s.parse().ok()
                            };
                            i = j + 1;
                        }
                    }
                }
                _ => {}
            }
        }
        atoms.push(RegexAtom { kind, min, max });
    }
    atoms
}

/// All end positions reachable by matching `atoms[ai..]` against
/// `text` starting at `pos` (bounded backtracking).
fn regex_ends(atoms: &[RegexAtom], ai: usize, text: &[char], pos: usize, out: &mut Vec<usize>) {
    if ai == atoms.len() {
        out.push(pos);
        return;
    }
    let atom = &atoms[ai];
    // Count the longest run of matching characters.
    let mut run = 0usize;
    while pos + run < text.len()
        && atom.max.map_or(true, |m| run < m)
        && atom.matches(text[pos + run])
    {
        run += 1;
    }
    // Try longest first (greedy), down to the minimum.
    for take in (atom.min..=run).rev() {
        regex_ends(atoms, ai + 1, text, pos + take, out);
    }
}

/// Suffix semantics: PG compiles the mask as `mask || '$'`, i.e.
/// some suffix of `text` must match the whole pattern.
fn regex_match_suffix(atoms: &[RegexAtom], text: &[char]) -> bool {
    for start in 0..=text.len() {
        let mut ends = Vec::new();
        regex_ends(atoms, 0, text, start, &mut ends);
        if ends.contains(&text.len()) {
            return true;
        }
    }
    false
}

/// Prefix semantics: PG compiles the mask as `'^' || mask`.
fn regex_match_prefix(atoms: &[RegexAtom], text: &[char]) -> bool {
    let mut ends = Vec::new();
    regex_ends(atoms, 0, text, 0, &mut ends);
    !ends.is_empty()
}

/// An affix condition (`AFFIX.issimple / isregis / pregex` in spell.c).
#[derive(Clone, Debug)]
enum Cond {
    /// Mask was `.` or empty: always applies.
    Always,
    /// Regis subset (regis.c).
    Regis(Vec<RegisNode>),
    /// Full-regex fallback (small engine above).
    Regex(Vec<RegexAtom>),
}

impl Cond {
    /// Build from a mask, mirroring `NIAddAffix` (spell.c).
    fn new(mask: &str) -> Cond {
        if mask == "." || mask.is_empty() {
            Cond::Always
        } else if is_regis(mask) {
            Cond::Regis(compile_regis(mask))
        } else {
            Cond::Regex(parse_regex(mask))
        }
    }

    /// Test the condition against the *derived* (candidate root)
    /// word, as `CheckAffix` does with its `newword`.
    fn check(&self, newword: &[char], issuffix: bool) -> bool {
        match self {
            Cond::Always => true,
            Cond::Regis(nodes) => regis_execute(nodes, newword, issuffix),
            Cond::Regex(atoms) => {
                if issuffix {
                    regex_match_suffix(atoms, newword)
                } else {
                    regex_match_prefix(atoms, newword)
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Affixes (AFFIX in spell.h / spell.c NIAddAffix).
// ---------------------------------------------------------------------------

/// One affix rule.
#[derive(Clone, Debug)]
struct Affix {
    /// The affix flag token this rule belongs to (case-sensitive).
    flag: String,
    /// `FF_SUFFIX` when true, `FF_PREFIX` otherwise.
    is_suffix: bool,
    /// Combined flag flags: FF_CROSSPRODUCT from the header plus the
    /// compound bits carried by the replacement's `/flags`
    /// (with the NIAddAffix adjustment: COMPOUNDONLY or
    /// COMPOUNDPERMIT imply the full COMPOUNDFLAG set when no
    /// BEGIN/MIDDLE/LAST bit is present).
    flagflags: u32,
    /// Strip string (`find`); empty when the rule strips nothing.
    find: String,
    /// Append string (`repl`); matched against the input word.
    repl: String,
    /// Condition on the derived word.
    cond: Cond,
}

/// A parsed affix file (the state NIImportAffixes / NIImportOOAffixes
/// leave in the `IspellDict` C struct).
struct AffixFile {
    mode: FlagMode,
    /// Hunspell `AF` alias table (index 0 is the empty set), when the
    /// affix file uses flag aliases (`Conf->useFlagAliases`).
    aliases: Option<Vec<String>>,
    /// Total alias slots including index 0 (`Conf->nAffixData` while
    /// aliases are in use), from the `AF <n>` header line.
    alias_slots: usize,
    /// Compound-flag definitions: flag token -> FF_* bits
    /// (`Conf->CompoundAffixFlags`).
    compound_defs: Vec<(String, u32)>,
    /// Any compound flag was defined (`Conf->usecompound`).
    use_compound: bool,
    /// All affix rules, in file order (sorted later, `cmpaffix`).
    affixes: Vec<Affix>,
}

impl AffixFile {
    /// `getCompoundAffixFlagValue` (spell.c): OR of the compound bits
    /// of every flag token in the set.
    fn compound_value(&self, tokens: &[String]) -> u32 {
        let mut v = 0u32;
        for t in tokens {
            for (name, bits) in &self.compound_defs {
                if name == t {
                    v |= bits;
                }
            }
        }
        v
    }

    /// `getAffixFlagSet` (spell.c): resolve a `/flags` reference,
    /// which is an alias index when the file uses `AF` aliases.
    fn resolve_flag_set(&self, s: &str) -> String {
        if let Some(aliases) = &self.aliases {
            if !s.is_empty() {
                let chars: Vec<char> = s.chars().collect();
                if let (Some(v), _) = parse_strtol(&chars) {
                    if v > 0 && (v as usize) < aliases.len() {
                        return aliases[v as usize].clone();
                    }
                    if v == 0 {
                        return String::new();
                    }
                }
            }
        }
        s.to_string()
    }

    /// Compound bits carried by an affix replacement's `/flags` part.
    fn compound_bits_of(&self, flagset: &str) -> u32 {
        let resolved = self.resolve_flag_set(flagset);
        match split_flag_set(self.mode, &resolved) {
            Ok(tokens) => self.compound_value(&tokens),
            Err(_) => 0,
        }
    }
}

/// `NIAddAffix` (spell.c): append a rule, applying the flagflags
/// adjustment for compound-only / compound-permit rules.
fn add_affix(
    list: &mut Vec<Affix>,
    flag: &str,
    mut flagflags: u32,
    mask: &str,
    find: &str,
    repl: &str,
    is_suffix: bool,
) {
    if (flagflags & FF_COMPOUNDONLY) != 0 || (flagflags & FF_COMPOUNDPERMITFLAG) != 0 {
        if flagflags & FF_COMPOUNDFLAG == 0 {
            flagflags |= FF_COMPOUNDFLAG;
        }
    }
    list.push(Affix {
        flag: flag.to_string(),
        is_suffix,
        flagflags,
        find: find.to_string(),
        repl: repl.to_string(),
        cond: Cond::new(mask),
    });
}

/// Split a line into whitespace-separated fields, stopping at a
/// field that starts with `#` (`get_nextfield`, spell.c).
fn split_fields(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in line.split_whitespace() {
        if tok.starts_with('#') {
            break;
        }
        out.push(tok.to_string());
    }
    out
}

/// Detect the new (MySpell/Hunspell) format the way `NIImportAffixes`
/// does: a line beginning (case-sensitively) with `PFX`, `SFX` or
/// `COMPOUNDFLAG` forces the OO importer.
fn is_new_format(text: &str) -> bool {
    text.lines().any(|line| {
        line.starts_with("PFX")
            || line.starts_with("SFX")
            || line.starts_with("COMPOUNDFLAG")
            || line.starts_with("COMPOUNDMIN")
    })
}

/// Parse an affix file, dispatching on format like `NIImportAffixes`.
fn parse_affix_file(text: &str) -> AffixFile {
    if is_new_format(text) {
        parse_oo_affixes(text)
    } else {
        parse_old_affixes(text)
    }
}

/// Record one compound-flag definition
/// (`addCompoundAffixFlagValue`, spell.c).
fn add_compound_def(file: &mut AffixFile, token: &str, value: u32) {
    let token = match file.mode {
        FlagMode::Num => match parse_strtol(&token.chars().collect::<Vec<_>>()) {
            (Some(v), _) => v.to_string(),
            _ => token.to_string(),
        },
        _ => token.to_string(),
    };
    file.compound_defs.push((token, value));
    file.use_compound = true;
}

/// `NIImportOOAffixes` (spell.c): Hunspell/MySpell affix format.
fn parse_oo_affixes(text: &str) -> AffixFile {
    let mut file = AffixFile {
        mode: FlagMode::Char,
        aliases: None,
        alias_slots: 0,
        compound_defs: Vec::new(),
        use_compound: false,
        affixes: Vec::new(),
    };

    // First pass: FLAG mode and compound-flag definitions, in file
    // order (spell.c scans the whole file once for these).
    for line in text.lines() {
        if line.is_empty() || line.starts_with(|c: char| c.is_whitespace()) || line.starts_with('#')
        {
            continue;
        }
        let (cmd, rest) = match line.find(|c: char| c.is_whitespace()) {
            Some(p) => (&line[..p], line[p..].trim_start()),
            None => (line, ""),
        };
        let token = rest.split_whitespace().next().unwrap_or("");
        match cmd {
            "COMPOUNDFLAG" => add_compound_def(&mut file, token, FF_COMPOUNDFLAG),
            "COMPOUNDBEGIN" => add_compound_def(&mut file, token, FF_COMPOUNDBEGIN),
            "COMPOUNDLAST" | "COMPOUNDEND" => add_compound_def(&mut file, token, FF_COMPOUNDLAST),
            "COMPOUNDMIDDLE" => add_compound_def(&mut file, token, FF_COMPOUNDMIDDLE),
            "ONLYINCOMPOUND" => add_compound_def(&mut file, token, FF_COMPOUNDONLY),
            "COMPOUNDPERMITFLAG" => add_compound_def(&mut file, token, FF_COMPOUNDPERMITFLAG),
            "COMPOUNDFORBIDFLAG" => add_compound_def(&mut file, token, FF_COMPOUNDFORBIDFLAG),
            "FLAG" => {
                if token.starts_with("long") {
                    file.mode = FlagMode::Long;
                } else if token.starts_with("num") {
                    file.mode = FlagMode::Num;
                }
                // "default" (and anything else PG rejects) leaves the
                // char mode in this port.
            }
            _ => {}
        }
    }

    // Second pass: AF aliases and PFX/SFX headers + rules.
    let mut is_suffix = false;
    let mut header_flagflags: u32 = 0;
    for line in text.lines() {
        if line.is_empty() || line.starts_with(|c: char| c.is_whitespace()) || line.starts_with('#')
        {
            continue;
        }
        let fields = split_fields(line);
        if fields.len() < 2 {
            continue;
        }
        let ptype = fields[0].to_lowercase();
        if ptype == "af" {
            match &mut file.aliases {
                None => {
                    // First AF line: the number of aliases; slot 0 is
                    // the empty flag set (NIImportOOAffixes).
                    let n: usize = fields[1].parse().unwrap_or(0);
                    file.alias_slots = n + 1;
                    file.aliases = Some(vec![String::new()]);
                }
                Some(table) => {
                    table.push(fields[1].clone());
                }
            }
            continue;
        }
        if fields.len() < 4 || (ptype != "sfx" && ptype != "pfx") {
            continue;
        }
        let sflag = fields[1].clone();
        let sflag_len = sflag.chars().count();
        if sflag_len == 0
            || (sflag_len > 1 && file.mode == FlagMode::Char)
            || (sflag_len > 2 && file.mode == FlagMode::Long)
        {
            continue;
        }
        if fields.len() == 4 {
            // Header: <type> <flag> <cross Y/N> <count>
            is_suffix = ptype == "sfx";
            header_flagflags = if fields[2] == "y" || fields[2] == "Y" {
                FF_CROSSPRODUCT
            } else {
                0
            };
        } else {
            // Rule: <type> <flag> <find> <repl> <mask>
            let find_raw = &fields[2];
            let repl_raw = &fields[3];
            let mask_raw = fields.get(4).map(|s| s.as_str()).unwrap_or("");
            let mut aflg = 0u32;
            let repl_before_slash;
            if let Some(slash) = repl_raw.find('/') {
                aflg = file.compound_bits_of(&repl_raw[slash + 1..]);
                repl_before_slash = &repl_raw[..slash];
            } else {
                repl_before_slash = repl_raw.as_str();
            }
            let find = if find_raw == "0" {
                String::new()
            } else {
                find_raw.to_lowercase()
            };
            let repl = if repl_before_slash == "0" {
                String::new()
            } else {
                repl_before_slash.to_lowercase()
            };
            let mask = mask_raw.to_lowercase();
            add_affix(
                &mut file.affixes,
                &sflag,
                header_flagflags | aflg,
                &mask,
                &find,
                &repl,
                is_suffix,
            );
        }
    }
    file
}

/// `parse_affentry` (spell.c): parse an old-format ispell affix
/// entry `<mask> > [-<find>,]<repl>` from a lowercased line.
/// Returns `(mask, find, repl)`.
fn parse_affentry(line: &str) -> Option<(String, String, String)> {
    #[derive(PartialEq)]
    enum St {
        WaitMask,
        InMask,
        WaitFind,
        InFind,
        WaitRepl,
        InRepl,
    }
    let mut mask = String::new();
    let mut find = String::new();
    let mut repl = String::new();
    let mut state = St::WaitMask;
    for c in line.chars() {
        match state {
            St::WaitMask => {
                if c == '#' {
                    return None;
                } else if !c.is_whitespace() {
                    mask.push(c);
                    state = St::InMask;
                }
            }
            St::InMask => {
                if c == '>' {
                    state = St::WaitFind;
                } else if !c.is_whitespace() {
                    mask.push(c);
                }
            }
            St::WaitFind => {
                if c == '-' {
                    state = St::InFind;
                } else if c.is_alphabetic() || c == '\'' {
                    repl.push(c);
                    state = St::InRepl;
                } else if !c.is_whitespace() {
                    return None; // PG: syntax error
                }
            }
            St::InFind => {
                if c == ',' {
                    state = St::WaitRepl;
                } else if c.is_alphabetic() {
                    find.push(c);
                } else if !c.is_whitespace() {
                    return None;
                }
            }
            St::WaitRepl => {
                if c == '-' {
                    break; // void repl
                } else if c.is_alphabetic() {
                    repl.push(c);
                    state = St::InRepl;
                } else if !c.is_whitespace() {
                    return None;
                }
            }
            St::InRepl => {
                if c == '#' {
                    break;
                } else if c.is_alphabetic() {
                    repl.push(c);
                } else if !c.is_whitespace() {
                    return None;
                }
            }
        }
    }
    if !mask.is_empty() && (!find.is_empty() || !repl.is_empty()) {
        Some((mask, find, repl))
    } else {
        None
    }
}

/// The old ispell-format branch of `NIImportAffixes` (spell.c).
fn parse_old_affixes(text: &str) -> AffixFile {
    let mut file = AffixFile {
        mode: FlagMode::Char,
        aliases: None,
        alias_slots: 0,
        compound_defs: Vec::new(),
        use_compound: false,
        affixes: Vec::new(),
    };
    let mut suffixes = false;
    let mut prefixes = false;
    let mut in_section = false;
    let mut cur_flag = String::new();
    let mut cur_flagflags: u32 = 0;

    for line in text.lines() {
        let lower = line.to_lowercase();
        if lower.starts_with('#') || lower.is_empty() {
            continue;
        }
        if lower.starts_with("compoundwords") {
            // Find the first 'l'/'L' in the *original* line, skip to
            // the end of that token, then take the next token as the
            // compound flag (spell.c NIImportAffixes).
            if let Some(pos) = line.find(|c| c == 'l' || c == 'L') {
                let tail = &line[pos..];
                let after_token = tail
                    .find(|c: char| c.is_whitespace())
                    .map(|p| tail[p..].trim_start())
                    .unwrap_or("");
                if let Some(tok) = after_token.split_whitespace().next() {
                    if !tok.is_empty() {
                        add_compound_def(&mut file, tok, FF_COMPOUNDFLAG);
                    }
                }
            }
            continue;
        }
        if lower.starts_with("suffixes") {
            suffixes = true;
            prefixes = false;
            in_section = true;
            continue;
        }
        if lower.starts_with("prefixes") {
            suffixes = false;
            prefixes = true;
            in_section = true;
            continue;
        }
        if lower.starts_with("flag") {
            // Parse from the original (case-sensitive) line.
            let mut s = &line[4.min(line.len())..];
            let mut flagflags = 0u32;
            s = s.trim_start();
            if let Some(rest) = s.strip_prefix('*') {
                flagflags |= FF_CROSSPRODUCT;
                s = rest;
            } else if let Some(rest) = s.strip_prefix('~') {
                flagflags |= FF_COMPOUNDONLY;
                s = rest;
            }
            if let Some(rest) = s.strip_prefix('\\') {
                s = rest;
            }
            let mut chars = s.chars();
            if let Some(c) = chars.next() {
                let after = chars.as_str();
                if after.is_empty()
                    || after.starts_with('#')
                    || after.starts_with(':')
                    || after.starts_with(|ch: char| ch.is_whitespace())
                {
                    cur_flag = c.to_string();
                    cur_flagflags = flagflags;
                }
            }
            continue;
        }
        if !in_section || (!suffixes && !prefixes) {
            continue;
        }
        if let Some((mask, find, repl)) = parse_affentry(&lower) {
            if cur_flag.is_empty() {
                continue;
            }
            add_affix(
                &mut file.affixes,
                &cur_flag.clone(),
                cur_flagflags,
                &mask,
                &find,
                &repl,
                suffixes,
            );
        }
    }
    file
}

// ---------------------------------------------------------------------------
// Dictionary (.dict) parsing — NIImportDictionary (spell.c).
// ---------------------------------------------------------------------------

/// One raw dictionary line: lowercased word + raw flag string.
struct DictLine {
    word: String,
    flag_raw: String,
}

/// Parse a `.dict` file. PG takes the word up to the first `/` or
/// whitespace, lowercases it, and takes the flag as the run of
/// printable non-space single-byte characters after the `/`.
fn parse_dict(text: &str) -> Vec<DictLine> {
    let mut out = Vec::new();
    for line in text.lines() {
        let (word_part, flag_raw) = match line.find('/') {
            Some(p) => {
                let flag: String = line[p + 1..]
                    .chars()
                    .take_while(|c| !c.is_whitespace() && c.is_ascii_graphic())
                    .collect();
                (&line[..p], flag)
            }
            None => (line, String::new()),
        };
        let word: String = word_part
            .chars()
            .take_while(|c| !c.is_whitespace())
            .collect::<String>()
            .to_lowercase();
        if word.is_empty() {
            continue;
        }
        out.push(DictLine { word, flag_raw });
    }
    out
}

// ---------------------------------------------------------------------------
// The built dictionary: word trie + affix tries (NISortDictionary /
// NISortAffixes, spell.c).
// ---------------------------------------------------------------------------

/// One node of the dictionary prefix tree (`SPNode` / `SPNodeData`).
#[derive(Default)]
struct WordNode {
    children: BTreeMap<char, usize>,
    is_word: bool,
    /// Merged compound flags of the word ending here
    /// (`SPNodeData.compoundflag`, after the mkSPNode adjustments).
    compound: u32,
    /// Index into `IspellDict::affix_sets` (`SPNodeData.affix`).
    affix_set: usize,
}

/// One node of an affix prefix tree (`AffixNode` / `AffixNodeData`).
/// For suffixes the tree is keyed by the replacement string read
/// backwards, exactly as `GETCHAR(..., FF_SUFFIX)` walks it.
#[derive(Default)]
struct AffixNode {
    children: BTreeMap<char, usize>,
    /// Indices (into the sorted affix array) of rules whose `repl`
    /// ends exactly at this node.
    affixes: Vec<usize>,
}

/// One compound-affix candidate (`CMPDAffix` in spell.c).
struct CompoundAffix {
    repl: Vec<char>,
    is_suffix: bool,
}

/// A loaded Ispell/Hunspell dictionary.
pub(crate) struct IspellDict {
    /// Distinct flag sets used by dictionary words
    /// (`Conf->AffixData`).
    affix_sets: Vec<Vec<String>>,
    /// Compound bits per affix set, precomputed
    /// (`makeCompoundFlags` without the mask).
    #[allow(dead_code)]
    affix_set_compound: Vec<u32>,
    /// Word trie (root at index 0).
    words: Vec<WordNode>,
    /// All affix rules sorted by `cmpaffix` (prefixes first).
    affixes: Vec<Affix>,
    /// Prefix affix trie + rules with empty `repl` (void affixes).
    prefix_trie: Vec<AffixNode>,
    void_prefix: Vec<usize>,
    /// Suffix affix trie + void affixes.
    suffix_trie: Vec<AffixNode>,
    void_suffix: Vec<usize>,
    /// `Conf->CompoundAffix`: unique minimal compound affixes.
    compound_affixes: Vec<CompoundAffix>,
    /// `Conf->usecompound`.
    use_compound: bool,
}

/// `cmpaffix` (spell.c): prefixes before suffixes; prefixes by
/// `repl` ascending, suffixes by `strbcmp` (compare from the end).
fn cmp_affix(a: &Affix, b: &Affix) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.is_suffix, b.is_suffix) {
        (false, true) => return Ordering::Less,
        (true, false) => return Ordering::Greater,
        _ => {}
    }
    if !a.is_suffix {
        a.repl.cmp(&b.repl)
    } else {
        strbcmp(&a.repl, &b.repl)
    }
}

/// `strbcmp` (spell.c) on strings: compare from the last character
/// backwards; a string that is a suffix of the other sorts first.
fn strbcmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (av.len(), bv.len());
    while i > 0 && j > 0 {
        match av[i - 1].cmp(&bv[j - 1]) {
            Ordering::Equal => {
                i -= 1;
                j -= 1;
            }
            other => return other,
        }
    }
    i.cmp(&j)
}

/// `strbncmp` (spell.c): `strbcmp` limited to `count` characters
/// counted from the ends; 0 when the first `count` end-characters
/// agree.
fn strbncmp_eq(a: &str, b: &str, count: usize) -> bool {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let (mut i, mut j, mut l) = (av.len(), bv.len(), count);
    while i > 0 && j > 0 && l > 0 {
        if av[i - 1] != bv[j - 1] {
            return false;
        }
        i -= 1;
        j -= 1;
        l -= 1;
    }
    // strbncmp returns 0 when count is exhausted or both strings
    // end together.
    l == 0 || (i == 0 && j == 0)
}

/// Build an affix trie over the `repl` strings of `affixes[from..to]`
/// (already sorted). Returns the trie and the void (empty-`repl`)
/// rule indices, mirroring `mkANode` + `mkVoidAffix`.
fn build_affix_trie(
    affixes: &[Affix],
    range: &[usize],
    is_suffix: bool,
) -> (Vec<AffixNode>, Vec<usize>) {
    let mut trie: Vec<AffixNode> = vec![AffixNode::default()];
    let mut void: Vec<usize> = Vec::new();
    for &ai in range {
        let repl: Vec<char> = affixes[ai].repl.chars().collect();
        if repl.is_empty() {
            void.push(ai);
            continue;
        }
        let mut node = 0usize;
        if is_suffix {
            for c in repl.iter().rev() {
                let next = match trie[node].children.get(c) {
                    Some(&n) => n,
                    None => {
                        let n = trie.len();
                        trie.push(AffixNode::default());
                        trie[node].children.insert(*c, n);
                        n
                    }
                };
                node = next;
            }
        } else {
            for c in &repl {
                let next = match trie[node].children.get(c) {
                    Some(&n) => n,
                    None => {
                        let n = trie.len();
                        trie.push(AffixNode::default());
                        trie[node].children.insert(*c, n);
                        n
                    }
                };
                node = next;
            }
        }
        trie[node].affixes.push(ai);
    }
    (trie, void)
}

impl IspellDict {
    /// Load by base file names as PG resolves them in `tsearch_data`
    /// (e.g. `dictfile="ispell_sample"`, `afffile="hunspell_sample"`).
    /// Returns `None` if either file is unknown, or when the pair
    /// fails PG's own validation (see [`validate_pair`]).
    pub(crate) fn load(dictfile: &str, afffile: &str) -> Option<IspellDict> {
        let dict_text = dict_source(dictfile)?;
        let affix_text = affix_source(afffile)?;
        if validate_pair(dictfile, afffile).is_err() {
            return None;
        }
        let affix_file = parse_affix_file(affix_text);
        let dict_lines = parse_dict(dict_text);

        // Resolve each word's flag set (NISortDictionary): via the AF
        // alias table when the affix file uses aliases, else by
        // tokenizing the raw flag string in the affix file's mode.
        let mut affix_sets: Vec<Vec<String>> = Vec::new();
        let mut set_index: HashMap<Vec<String>, usize> = HashMap::new();
        let mut word_sets: HashMap<String, (usize, Vec<bool>)> = HashMap::new();
        // word -> (affix set id, per-entry "has COMPOUNDONLY" list is
        // folded into the compound computation below)
        let mut word_entries: HashMap<String, Vec<Vec<String>>> = HashMap::new();
        for line in &dict_lines {
            let tokens: Vec<String> = if let Some(aliases) = &affix_file.aliases {
                if line.flag_raw.is_empty() {
                    Vec::new()
                } else {
                    let chars: Vec<char> = line.flag_raw.chars().collect();
                    match parse_strtol(&chars) {
                        (Some(v), _) if v >= 0 && (v as usize) < aliases.len() => {
                            match split_flag_set(affix_file.mode, &aliases[v as usize]) {
                                Ok(t) => t,
                                Err(_) => return None,
                            }
                        }
                        _ => return None,
                    }
                }
            } else {
                match split_flag_set(affix_file.mode, &line.flag_raw) {
                    Ok(t) => t,
                    Err(_) => return None,
                }
            };
            word_entries
                .entry(line.word.clone())
                .or_default()
                .push(tokens);
        }
        for (word, entries) in &word_entries {
            // MergeAffix: concatenation of all entries' flag tokens.
            let mut merged: Vec<String> = Vec::new();
            let mut only_flags: Vec<bool> = Vec::new();
            for e in entries {
                let v = affix_file.compound_value(e) & FF_COMPOUNDFLAGMASK;
                only_flags.push(v & FF_COMPOUNDONLY != 0);
                merged.extend(e.iter().cloned());
            }
            let id = match set_index.get(&merged) {
                Some(&id) => id,
                None => {
                    let id = affix_sets.len();
                    affix_sets.push(merged.clone());
                    set_index.insert(merged, id);
                    id
                }
            };
            word_sets.insert(word.clone(), (id, only_flags));
        }
        let affix_set_compound: Vec<u32> = affix_sets
            .iter()
            .map(|s| affix_file.compound_value(s))
            .collect();

        // Word trie (mkSPNode), with the compound-flag adjustments:
        // COMPOUNDONLY with no BEGIN/MIDDLE/LAST gains the full
        // COMPOUNDFLAG set; when duplicate entries disagree on
        // COMPOUNDONLY it is cleared (mkSPNode clearCompoundOnly).
        let mut words: Vec<WordNode> = vec![WordNode::default()];
        for (word, (set_id, only_flags)) in &word_sets {
            let mut compound = affix_set_compound[*set_id] & FF_COMPOUNDFLAGMASK;
            if compound & FF_COMPOUNDONLY != 0 && compound & FF_COMPOUNDFLAG == 0 {
                compound |= FF_COMPOUNDFLAG;
            }
            if only_flags.iter().any(|&o| o) && !only_flags.iter().all(|&o| o) {
                compound &= !FF_COMPOUNDONLY;
            }
            let mut node = 0usize;
            for c in word.chars() {
                let next = match words[node].children.get(&c) {
                    Some(&n) => n,
                    None => {
                        let n = words.len();
                        words.push(WordNode::default());
                        words[node].children.insert(c, n);
                        n
                    }
                };
                node = next;
            }
            words[node].is_word = true;
            words[node].compound = compound;
            words[node].affix_set = *set_id;
        }

        // Affixes: sort by cmpaffix, build tries and the compound
        // affix list (NISortAffixes).
        let mut affixes = affix_file.affixes.clone();
        affixes.sort_by(cmp_affix);
        let first_suffix = affixes
            .iter()
            .position(|a| a.is_suffix)
            .unwrap_or(affixes.len());
        let prefix_range: Vec<usize> = (0..first_suffix).collect();
        let suffix_range: Vec<usize> = (first_suffix..affixes.len()).collect();
        let (prefix_trie, void_prefix) = build_affix_trie(&affixes, &prefix_range, false);
        let (suffix_trie, void_suffix) = build_affix_trie(&affixes, &suffix_range, true);

        // IsAffixFlagInUse over all dictionary flag sets.
        let flag_in_use = |flag: &str| affix_sets.iter().any(|s| s.iter().any(|t| t == flag));
        let mut compound_affixes: Vec<CompoundAffix> = Vec::new();
        for a in &affixes {
            if a.flagflags & FF_COMPOUNDFLAG == 0 || a.repl.is_empty() {
                continue;
            }
            if !flag_in_use(&a.flag) {
                continue;
            }
            // Leave only unique and minimal affixes (NISortAffixes).
            if let Some(prev) = compound_affixes.last() {
                if prev.is_suffix == a.is_suffix
                    && strbncmp_eq(
                        &prev.repl.iter().collect::<String>(),
                        &a.repl,
                        prev.repl.len(),
                    )
                {
                    continue;
                }
            }
            compound_affixes.push(CompoundAffix {
                repl: a.repl.chars().collect(),
                is_suffix: a.is_suffix,
            });
        }

        Some(IspellDict {
            affix_sets,
            affix_set_compound,
            words,
            affixes,
            prefix_trie,
            void_prefix,
            suffix_trie,
            void_suffix,
            compound_affixes,
            use_compound: affix_file.use_compound,
        })
    }

    /// `IsAffixFlagInUse` (spell.c): does the affix set contain the
    /// flag? The empty flag always matches.
    fn flag_in_set(&self, set: usize, flag: &str) -> bool {
        if flag.is_empty() {
            return true;
        }
        self.affix_sets[set].iter().any(|t| t == flag)
    }

    /// `FindWord` (spell.c): is `word` a dictionary word whose flag
    /// set contains `affixflag`, honouring compound restrictions
    /// under the context `flag` (0, or one of BEGIN/MIDDLE/LAST)?
    fn find_word(&self, word: &[char], affixflag: &str, flag: u32) -> bool {
        let flag = flag & FF_COMPOUNDFLAGMASK;
        let mut node = 0usize;
        for (i, c) in word.iter().enumerate() {
            match self.words[node].children.get(c) {
                Some(&n) => node = n,
                None => return false,
            }
            if i + 1 == word.len() {
                let data = &self.words[node];
                if !data.is_word {
                    return false;
                }
                if flag == 0 {
                    if data.compound & FF_COMPOUNDONLY != 0 {
                        return false;
                    }
                } else if flag & data.compound == 0 {
                    return false;
                }
                return self.flag_in_set(data.affix_set, affixflag);
            }
        }
        false // empty word is never a dictionary word here
    }
}

// ---------------------------------------------------------------------------
// CheckAffix (spell.c).
// ---------------------------------------------------------------------------

impl IspellDict {
    /// Apply one affix rule to `word`, returning the derived root
    /// form. `ctxflag` is the compound context (0 / BEGIN / MIDDLE /
    /// LAST); `baselen` mirrors the C in/out parameter used to
    /// reject prefix+stem+suffix overlaps.
    fn check_affix(
        &self,
        word: &[char],
        affix: &Affix,
        ctxflag: u32,
        baselen: Option<&mut usize>,
    ) -> Option<Vec<char>> {
        // Compound allow flags (CheckAffix, spell.c).
        if ctxflag == 0 {
            if affix.flagflags & FF_COMPOUNDONLY != 0 {
                return None;
            }
        } else if ctxflag & FF_COMPOUNDBEGIN != 0 {
            if affix.flagflags & FF_COMPOUNDFORBIDFLAG != 0 {
                return None;
            }
            if affix.flagflags & FF_COMPOUNDBEGIN == 0 && affix.is_suffix {
                return None;
            }
        } else if ctxflag & FF_COMPOUNDMIDDLE != 0 {
            if affix.flagflags & FF_COMPOUNDMIDDLE == 0
                || affix.flagflags & FF_COMPOUNDFORBIDFLAG != 0
            {
                return None;
            }
        } else if ctxflag & FF_COMPOUNDLAST != 0 {
            if affix.flagflags & FF_COMPOUNDFORBIDFLAG != 0 {
                return None;
            }
            if affix.flagflags & FF_COMPOUNDLAST == 0 && !affix.is_suffix {
                return None;
            }
        }

        let replen = affix.repl.chars().count();
        if word.len() < replen {
            return None;
        }
        let find: Vec<char> = affix.find.chars().collect();
        let newword: Vec<char> = if affix.is_suffix {
            let keeplen = word.len() - replen;
            let mut nw: Vec<char> = word[..keeplen].to_vec();
            nw.extend_from_slice(&find);
            if let Some(b) = baselen {
                *b = keeplen;
            }
            nw
        } else {
            if let Some(b) = baselen.as_ref() {
                if **b + find.len() <= replen {
                    return None;
                }
            }
            let mut nw: Vec<char> = find.clone();
            nw.extend_from_slice(&word[replen..]);
            nw
        };
        if newword.len() >= 2 * MAXNORMLEN {
            return None;
        }
        if affix.cond.check(&newword, affix.is_suffix) {
            Some(newword)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Affix search iteration (FindAffixes, spell.c).
// ---------------------------------------------------------------------------

/// Iterator over successive affix-trie matches for a word, in
/// increasing `repl` length order, void (empty-`repl`) rules first —
/// the sequence `FindAffixes` returns across calls.
struct AffixSearch<'a> {
    trie: &'a [AffixNode],
    void: &'a [usize],
    is_suffix: bool,
    node: Option<usize>,
    level: usize,
    void_pending: bool,
}

impl<'a> AffixSearch<'a> {
    fn new(trie: &'a [AffixNode], void: &'a [usize], is_suffix: bool) -> Self {
        AffixSearch {
            trie,
            void,
            is_suffix,
            node: Some(0),
            level: 0,
            void_pending: true,
        }
    }

    /// Next batch of affix indices sharing one `repl`, or `None`.
    fn next_batch(&mut self, word: &[char]) -> Option<&'a [usize]> {
        if self.void_pending {
            self.void_pending = false;
            if !self.void.is_empty() {
                return Some(self.void);
            }
        }
        loop {
            let node = self.node?;
            if self.level >= word.len() {
                self.node = None;
                return None;
            }
            let c = if self.is_suffix {
                word[word.len() - 1 - self.level]
            } else {
                word[self.level]
            };
            match self.trie[node].children.get(&c) {
                Some(&child) => {
                    self.level += 1;
                    self.node = Some(child);
                    if !self.trie[child].affixes.is_empty() {
                        return Some(&self.trie[child].affixes);
                    }
                }
                None => {
                    self.node = None;
                    return None;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// NormalizeSubWord / SplitToVariants / NINormalizeWord (spell.c).
// ---------------------------------------------------------------------------

/// `addToResult` (spell.c): append unless equal to the last form.
fn add_to_result(forms: &mut Vec<String>, word: &str) {
    if forms.len() >= MAX_NORM - 1 {
        return;
    }
    if forms.last().map(|s| s.as_str()) != Some(word) {
        forms.push(word.to_string());
    }
}

fn chars_to_string(chars: &[char]) -> String {
    chars.iter().collect()
}

impl IspellDict {
    /// `NormalizeSubWord` (spell.c): all root forms of one
    /// (sub)word under compound context `flag`.
    fn normalize_sub_word(&self, word: &[char], flag: u32) -> Option<Vec<String>> {
        if word.len() > MAXNORMLEN {
            return None;
        }
        let mut forms: Vec<String> = Vec::new();

        // The word itself.
        if self.find_word(word, "", flag) {
            forms.push(chars_to_string(word));
        }

        // Prefixes only.
        let mut psearch = AffixSearch::new(&self.prefix_trie, &self.void_prefix, false);
        while let Some(batch) = psearch.next_batch(word) {
            for &ai in batch {
                let affix = &self.affixes[ai];
                if let Some(newword) = self.check_affix(word, affix, flag, None) {
                    if self.find_word(&newword, &affix.flag, flag) {
                        add_to_result(&mut forms, &chars_to_string(&newword));
                    }
                }
            }
        }

        // Suffixes, then prefix+suffix cross products.
        let mut ssearch = AffixSearch::new(&self.suffix_trie, &self.void_suffix, true);
        while let Some(batch) = ssearch.next_batch(word) {
            let mut baselen = 0usize;
            for &ai in batch {
                let affix = &self.affixes[ai];
                let mut bl = baselen;
                if let Some(newword) = self.check_affix(word, affix, flag, Some(&mut bl)) {
                    baselen = bl;
                    if self.find_word(&newword, &affix.flag, flag) {
                        add_to_result(&mut forms, &chars_to_string(&newword));
                    }
                    // Cross prefixes on the suffix-stripped word.
                    let mut psearch2 =
                        AffixSearch::new(&self.prefix_trie, &self.void_prefix, false);
                    while let Some(pbatch) = psearch2.next_batch(&newword) {
                        for &pai in pbatch {
                            let paffix = &self.affixes[pai];
                            let mut pbl = baselen;
                            if let Some(pnewword) =
                                self.check_affix(&newword, paffix, flag, Some(&mut pbl))
                            {
                                let ff =
                                    if paffix.flagflags & affix.flagflags & FF_CROSSPRODUCT != 0 {
                                        ""
                                    } else {
                                        paffix.flag.as_str()
                                    };
                                if self.find_word(&pnewword, ff, flag) {
                                    add_to_result(&mut forms, &chars_to_string(&pnewword));
                                }
                            }
                        }
                    }
                }
            }
        }

        if forms.is_empty() { None } else { Some(forms) }
    }

    /// `CheckCompoundAffixes` (spell.c): scan the compound-affix
    /// list from `cursor`; on a match, advance the cursor past it
    /// and return the length contribution (the affix length for
    /// suffixes — plus the strstr offset when not in place — and 0
    /// for prefixes).
    fn check_compound_affixes(
        &self,
        cursor: &mut usize,
        rest: &[char],
        in_place: bool,
    ) -> Option<usize> {
        while *cursor < self.compound_affixes.len() {
            let ca = &self.compound_affixes[*cursor];
            *cursor += 1;
            if rest.len() > ca.repl.len() {
                if in_place {
                    if rest[..ca.repl.len()] == ca.repl[..] {
                        return Some(if ca.is_suffix { ca.repl.len() } else { 0 });
                    }
                } else if let Some(pos) = find_subslice(rest, &ca.repl) {
                    return Some(if ca.is_suffix { ca.repl.len() + pos } else { 0 });
                }
            }
        }
        None
    }

    /// `SplitToVariants` (spell.c): split `word` into compound
    /// parts. `snode` is the dictionary-trie node to continue from
    /// (the node *containing* the next level, as in the C code —
    /// the recursion passes the current node, not the child), or
    /// `None` for the root / a dead path. Returns the chain of
    /// variants in C linked-list order.
    fn split_to_variants(
        &self,
        snode: Option<usize>,
        orig: &[String],
        word: &[char],
        startpos: usize,
        minpos: isize,
        depth: usize,
    ) -> Vec<Vec<String>> {
        // var chain; element 0 is this frame's SplitVar.
        let mut chain: Vec<Vec<String>> = vec![orig.to_vec()];
        if depth > 512 {
            // PG guards with check_stack_depth(); bail out with the
            // unsplit remainder rather than overflowing.
            chain[0].push(chars_to_string(&word[startpos..]));
            return chain;
        }
        let mut notprobed = vec![true; word.len()];
        let mut node: Option<usize> = Some(snode.unwrap_or(0));
        let mut level: isize = if snode.is_some() {
            minpos
        } else {
            startpos as isize
        };
        let mut startpos = startpos;
        let wordlen = word.len() as isize;

        while level < wordlen {
            // Compound-affix (epenthesis) scan.
            let mut caff_cursor = 0usize;
            while level > startpos as isize {
                let rest = &word[level as usize..];
                let Some(ret) = self.check_compound_affixes(&mut caff_cursor, rest, node.is_some())
                else {
                    break;
                };
                let lenaff = (level - startpos as isize) as usize + ret;
                if !notprobed[startpos + lenaff - 1] {
                    continue;
                }
                if level + lenaff as isize - 1 <= minpos {
                    continue;
                }
                if lenaff >= MAXNORMLEN {
                    continue;
                }
                let buf: Vec<char> = word[startpos..startpos + lenaff].to_vec();
                let compoundflag = if level == 0 {
                    FF_COMPOUNDBEGIN
                } else if level == wordlen - 1 {
                    FF_COMPOUNDLAST
                } else {
                    FF_COMPOUNDMIDDLE
                };
                if let Some(subres) = self.normalize_sub_word(&buf, compoundflag) {
                    let mut new_stems = chain[0].clone();
                    new_stems.extend(subres);
                    notprobed[startpos + lenaff - 1] = false;
                    let rec = self.split_to_variants(
                        None,
                        &new_stems,
                        word,
                        startpos + lenaff,
                        (startpos + lenaff) as isize,
                        depth + 1,
                    );
                    chain.extend(rec);
                }
            }

            let Some(nidx) = node else { break };
            let c = word[level as usize];
            let entry = self.words[nidx].children.get(&c).map(|&child| {
                let d = &self.words[child];
                (child, d.is_word, d.compound, d.children.is_empty())
            });
            let Some((child, is_word, compound, child_is_leaf)) = entry else {
                node = None;
                level += 1;
                continue;
            };
            // PG: node = StopMiddle->node, which is NULL when no
            // longer word extends this prefix.
            let next_node: Option<usize> = if child_is_leaf { None } else { Some(child) };
            let compoundflag = if startpos == 0 {
                FF_COMPOUNDBEGIN
            } else if level == wordlen - 1 {
                FF_COMPOUNDLAST
            } else {
                FF_COMPOUNDMIDDLE
            };
            if is_word && (compound & compoundflag) != 0 && notprobed[level as usize] {
                if level > minpos {
                    if wordlen == level + 1 {
                        // Last word of the compound.
                        chain[0].push(chars_to_string(&word[startpos..]));
                        return chain;
                    }
                    // Search for a longer word at the same point:
                    // recurse with the *current* node and this frame's
                    // stems, then take the word just found and restart
                    // from the root.
                    let rec = self.split_to_variants(
                        Some(nidx),
                        &chain[0].clone(),
                        word,
                        startpos,
                        level,
                        depth + 1,
                    );
                    chain.extend(rec);
                    level += 1;
                    chain[0].push(chars_to_string(&word[startpos..level as usize]));
                    node = Some(0);
                    startpos = level as usize;
                    continue;
                }
            }
            // Descend: in this port the child node index itself is
            // the next trie level (PG: node = StopMiddle->node).
            node = next_node;
            level += 1;
        }

        chain[0].push(chars_to_string(&word[startpos..]));
        chain
    }

    /// PG `NINormalizeWord` + `dispell_lexize` (dict_ispell.c):
    /// return the list of normalized lexemes (root forms) for
    /// `word`. The input is lowercased first, exactly as
    /// `dispell_lexize` lowercases with `str_tolower`. An empty
    /// vector corresponds to PG returning NULL (no lexemes).
    /// PG's `NINormalizeWord` with variant structure preserved:
    /// each returned variant is a list of lexemes that belong
    /// together (ANDed by tsquery morph; the whole word's plain
    /// normalized forms are one-lexeme variants, and each compound
    /// split + last-part form is one multi-lexeme variant).
    /// `None` = the word is not in the dictionary at all (PG's
    /// NINormalizeWord returns NULL, so dispell_lexize yields NULL).
    pub(crate) fn lexize_variants(&self, word: &str) -> Option<Vec<Vec<String>>> {
        let lowered = word.to_lowercase();
        let wchars: Vec<char> = lowered.chars().collect();
        let mut variants: Vec<Vec<String>> = Vec::new();

        if let Some(forms) = self.normalize_sub_word(&wchars, 0) {
            for f in forms {
                variants.push(vec![f]);
            }
        }

        if self.use_compound {
            let chain = self.split_to_variants(None, &[], &wchars, 0, -1, 0);
            for var in &chain {
                if var.len() > 1 {
                    let last: Vec<char> = var[var.len() - 1].chars().collect();
                    if let Some(subres) = self.normalize_sub_word(&last, FF_COMPOUNDLAST) {
                        for sub in &subres {
                            let mut v: Vec<String> = var[..var.len() - 1].to_vec();
                            v.push(sub.clone());
                            variants.push(v);
                        }
                    }
                }
            }
        }

        if variants.is_empty() {
            None
        } else {
            Some(variants)
        }
    }
}

/// Find `needle` in `haystack` (`strstr` for char slices).
fn find_subslice(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

// ---------------------------------------------------------------------------
// Pair validation (the errors NISortDictionary / NIImportAffixes raise
// while a CREATE TEXT SEARCH DICTIONARY is being built).
// ---------------------------------------------------------------------------

/// Validate a (dictfile, afffile) pair the way PG does while loading
/// it in `dispell_init` (dict_ispell.c): dictionary first, then
/// affixes, then `NISortDictionary`. Returns `Err` with PG's exact
/// error message for the mismatches exercised by tsdicts.sql:
///
/// * affix file uses `AF` aliases but a dictionary flag is not a
///   valid alias index -> `invalid affix alias "<flag>"`
///   (NISortDictionary, spell.c);
/// * affix file uses `FLAG num` but a dictionary flag set is not
///   numeric -> `invalid affix flag "<flag>"` /
///   `affix flag "<flag>" is out of range`
///   (getNextFlagFromString via makeCompoundFlags in mkSPNode);
/// * affix file uses `FLAG long` but a dictionary flag set has odd
///   length -> `invalid affix flag "<flag>" with "long" flag value`.
///
/// Unknown file names yield an `Err` describing the missing file.
pub(crate) fn validate_pair(dictfile: &str, afffile: &str) -> Result<(), String> {
    let dict_text = dict_source(dictfile)
        .ok_or_else(|| format!("could not open dictionary file \"{dictfile}.dict\""))?;
    let affix_text = affix_source(afffile)
        .ok_or_else(|| format!("could not open affix file \"{afffile}.affix\""))?;
    let affix_file = parse_affix_file(affix_text);
    let dict_lines = parse_dict(dict_text);

    if let Some(aliases) = &affix_file.aliases {
        // NISortDictionary alias branch, in dictionary file order.
        let n_affix_data = affix_file.alias_slots;
        for line in &dict_lines {
            let flag = &line.flag_raw;
            if flag.is_empty() {
                continue;
            }
            let chars: Vec<char> = flag.chars().collect();
            let (value, consumed) = parse_strtol(&chars);
            let Some(v) = value else {
                return Err(format!("invalid affix alias \"{flag}\""));
            };
            if v < 0 || v as usize > n_affix_data {
                return Err(format!("invalid affix alias \"{flag}\""));
            }
            if (v as usize) < aliases.len() && v > 0 && aliases[v as usize].is_empty() {
                // PG: AffixData[curaffix] == NULL. (Only reachable
                // with an incomplete AF table.)
                return Err(format!("invalid affix alias \"{flag}\""));
            }
            // Trailing garbage after the number is an error unless
            // it is a digit or whitespace (spell.c checks *end).
            if consumed < chars.len() {
                let c = chars[consumed];
                if !c.is_ascii_digit() && !c.is_whitespace() {
                    return Err(format!("invalid affix alias \"{flag}\""));
                }
            }
        }
        return Ok(());
    }

    // Non-alias mode: mkSPNode computes makeCompoundFlags for every
    // dictionary word (in word order), which tokenizes each flag
    // set with getNextFlagFromString. That is where malformed
    // num/long flag sets raise. With no compound flags defined the
    // C code returns before tokenizing.
    if !affix_file.compound_defs.is_empty()
        && matches!(affix_file.mode, FlagMode::Num | FlagMode::Long)
    {
        let mut words: Vec<&DictLine> = dict_lines.iter().collect();
        words.sort_by(|a, b| a.word.cmp(&b.word));
        let mut seen: Vec<&str> = Vec::new();
        for line in words {
            if seen.contains(&line.word.as_str()) {
                continue;
            }
            seen.push(line.word.as_str());
            if line.flag_raw.is_empty() {
                continue;
            }
            split_flag_set(affix_file.mode, &line.flag_raw)?;
        }
    }
    Ok(())
}
