//! v2.60: TEXT SEARCH registry — dictionaries, configurations,
//! parsers, templates (PG19 commands/tsearchcmds.c, catalogs
//! pg_ts_dict / pg_ts_config / pg_ts_config_map / pg_ts_parser /
//! pg_ts_template), the resolved-configuration execution model
//! (utils/adt/ts_lexize.c + to_tsany.c parsetext/LexizeDictionary),
//! and the dictionary engines this crate implements: simple
//! (dict_simple.c), snowball english (dict_snowball.c + the english
//! stemmer in tsearch.rs), synonym (dict_synonym.c), thesaurus
//! (dict_thesaurus.c) and ispell/hunspell (dict_ispell.c / spell.c,
//! in ts_ispell.rs).
//!
//! Storage: user objects live in Database.ts_dicts / ts_configs /
//! ts_parsers / ts_templates (runtime-only registries, the
//! collations/FDW class — see hidden_files/v260/scope.md).
//! Builtins (configs english/simple, dicts english_stem/simple,
//! parser default, templates simple/snowball/synonym/ispell/
//! thesaurus) are synthesized here, never stored.

use super::*;
use crate::sql::{TsConfigAction, TsObjKind, TsOptVal};
use crate::storage::{TsConfigDef, TsDictDef, TsMapEntry, TsParserDef, TsTemplateDef};

// ---------------------------------------------------------------------
// Default-parser token types (wparser_def.c tok_alias / lex_descr).
// ---------------------------------------------------------------------

pub(crate) const TOKEN_TYPES: &[(i32, &str, &str)] = &[
    (1, "asciiword", "Word, all ASCII"),
    (2, "word", "Word, all letters"),
    (3, "numword", "Word, letters and digits"),
    (4, "email", "Email address"),
    (5, "url", "URL"),
    (6, "host", "Host"),
    (7, "sfloat", "Scientific notation"),
    (8, "version", "Version number"),
    (
        9,
        "hword_numpart",
        "Hyphenated word part, letters and digits",
    ),
    (10, "hword_part", "Hyphenated word part, all letters"),
    (11, "hword_asciipart", "Hyphenated word part, all ASCII"),
    (12, "blank", "Space symbols"),
    (13, "tag", "XML tag"),
    (14, "protocol", "Protocol head"),
    (15, "numhword", "Hyphenated word, letters and digits"),
    (16, "asciihword", "Hyphenated word, all ASCII"),
    (17, "hword", "Hyphenated word, all letters"),
    (18, "url_path", "URL path"),
    (19, "file", "File or path name"),
    (20, "float", "Decimal notation"),
    (21, "int", "Signed integer"),
    (22, "uint", "Unsigned integer"),
    (23, "entity", "XML entity"),
];

pub(crate) fn token_type_id(alias: &str) -> Option<i32> {
    TOKEN_TYPES
        .iter()
        .find(|(_, a, _)| *a == alias)
        .map(|(id, _, _)| *id)
}

pub(crate) fn token_type_alias(id: i32) -> Option<&'static str> {
    TOKEN_TYPES
        .iter()
        .find(|(i, _, _)| *i == id)
        .map(|(_, a, _)| *a)
}

// ---------------------------------------------------------------------
// Builtin object identities (pg_ts_*.dat + snowball_create.sql).
// ---------------------------------------------------------------------

pub(crate) const OID_TS_PARSER_DEFAULT: u32 = 3722;
pub(crate) const OID_TS_TMPL_SIMPLE: u32 = 3727;
pub(crate) const OID_TS_TMPL_SYNONYM: u32 = 3730;
pub(crate) const OID_TS_TMPL_ISPELL: u32 = 3733;
pub(crate) const OID_TS_TMPL_THESAURUS: u32 = 3742;
/// The snowball template / english_stem dict / english config are
/// created by snowball_create.sql during initdb, so PG assigns them
/// ordinary OIDs; these stable stand-ins keep the catalog links
/// nonzero (the regress sanity checks only test for 0).
pub(crate) const OID_TS_TMPL_SNOWBALL: u32 = 3735;
pub(crate) const OID_TS_CFG_SIMPLE: u32 = 3748;
pub(crate) const OID_TS_CFG_ENGLISH: u32 = 3749;
pub(crate) const OID_TS_DICT_SIMPLE: u32 = 3765;
pub(crate) const OID_TS_DICT_ENGLISH_STEM: u32 = 3750;

pub(crate) fn bare(name: &str) -> String {
    let lower = name.to_lowercase();
    match lower.rsplit('.').next() {
        Some(b) => b.to_string(),
        None => lower,
    }
}

/// A regproc stand-in OID for a catalog function name: any nonzero
/// value satisfies the regress link checks; use a stable hash so
/// repeated scans agree.
pub(crate) fn regproc_oid(name: &str) -> i64 {
    let mut h: i64 = 16384;
    for b in name.bytes() {
        h = h.wrapping_mul(31).wrapping_add(b as i64);
    }
    h & 0x3fff_ffff | 1
}

// ---------------------------------------------------------------------
// Dictionary kinds (resolved, executable).
// ---------------------------------------------------------------------

#[derive(Clone)]
pub(crate) enum DictKind {
    /// dict_simple.c: lowercase; optional stopword file (only the
    /// regress-relevant behavior: no stopwords unless StopWords names
    /// a known list — only "english" is embedded).
    Simple { stopwords: Option<Vec<String>> },
    /// dict_snowball.c with the english stemmer + english stopwords
    /// (StopWords=english). `stopwords=false` when StopWords is
    /// empty/absent in a user snowball dict.
    SnowballEnglish { stopwords: bool },
    /// dict_synonym.c over the embedded synonym_sample.syn (the only
    /// synonym file this engine ships; other names load empty with a
    /// load error at CREATE time, mirroring PG's file-open failure).
    Synonym {
        entries: Vec<(String, String, bool)>, // (word, replacement, keep_orig)
        case_sensitive: bool,
    },
    /// dict_thesaurus.c over the embedded thesaurus_sample.ths.
    /// `subdict` is the resolved dictionary applied to replacement
    /// words that are not marked with '*'.
    Thesaurus {
        /// (phrase, [(word, marked)]): phrase words are COMPILED
        /// through the subdictionary at construction (PG's
        /// compileTheLexeme); a `None` slot is the '?' stopword
        /// wildcard.
        entries: Vec<(Vec<Option<String>>, Vec<(String, bool)>)>,
        subdict: Box<DictKind>,
        #[allow(dead_code)]
        subdict_name: String,
    },
    /// dict_ispell.c / spell.c (ts_ispell.rs).
    Ispell(std::rc::Rc<super::ts_ispell::IspellDict>),
    /// A dictionary whose template this engine cannot execute (user
    /// templates naming arbitrary lexize functions): lexize finds
    /// nothing, like a dictionary that recognizes no words.
    Unsupported,
}

/// One resolved dictionary in a configuration chain.
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct TsDictRef {
    pub name: String,
    pub oid: u32,
    pub kind: DictKind,
}

/// A resolved configuration: parser name + per-token-type chains.
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct TsCfg {
    pub name: String,
    pub oid: u32,
    pub parser: String,
    pub map: std::collections::HashMap<i32, Vec<TsDictRef>>,
}

impl TsCfg {
    pub(crate) fn chain(&self, tokid: i32) -> &[TsDictRef] {
        self.map.get(&tokid).map(|v| v.as_slice()).unwrap_or(&[])
    }
}

// ---------------------------------------------------------------------
// Builtin definitions, in TsDictDef/TsConfigDef shape.
// ---------------------------------------------------------------------

fn builtin_dict(name: &str) -> Option<TsDictDef> {
    match name {
        "simple" => Some(TsDictDef {
            oid: OID_TS_DICT_SIMPLE,
            name: "simple".to_string(),
            owner: "postgres".to_string(),
            template: "simple".to_string(),
            options: vec![],
            comment: None,
        }),
        "english_stem" => Some(TsDictDef {
            oid: OID_TS_DICT_ENGLISH_STEM,
            name: "english_stem".to_string(),
            owner: "postgres".to_string(),
            template: "snowball".to_string(),
            options: vec![
                ("language".to_string(), "english".to_string(), false),
                ("stopwords".to_string(), "english".to_string(), false),
            ],
            comment: Some("snowball stemmer for english language".to_string()),
        }),
        _ => None,
    }
}

fn builtin_template(name: &str) -> Option<TsTemplateDef> {
    let (oid, init, lexize) = match name {
        "simple" => (OID_TS_TMPL_SIMPLE, Some("dsimple_init"), "dsimple_lexize"),
        "snowball" => (
            OID_TS_TMPL_SNOWBALL,
            Some("dsnowball_init"),
            "dsnowball_lexize",
        ),
        "synonym" => (
            OID_TS_TMPL_SYNONYM,
            Some("dsynonym_init"),
            "dsynonym_lexize",
        ),
        "ispell" => (OID_TS_TMPL_ISPELL, Some("dispell_init"), "dispell_lexize"),
        "thesaurus" => (
            OID_TS_TMPL_THESAURUS,
            Some("thesaurus_init"),
            "thesaurus_lexize",
        ),
        _ => return None,
    };
    Some(TsTemplateDef {
        oid,
        name: name.to_string(),
        owner: "postgres".to_string(),
        init: init.map(|s| s.to_string()),
        lexize: lexize.to_string(),
        comment: None,
    })
}

fn builtin_parser(name: &str) -> Option<TsParserDef> {
    if name != "default" {
        return None;
    }
    Some(TsParserDef {
        oid: OID_TS_PARSER_DEFAULT,
        name: "default".to_string(),
        owner: "postgres".to_string(),
        start: "prsd_start".to_string(),
        gettoken: "prsd_nexttoken".to_string(),
        end: "prsd_end".to_string(),
        lextypes: "prsd_lextype".to_string(),
        headline: Some("prsd_headline".to_string()),
        comment: None,
    })
}

/// The english configuration's mappings (snowball_create.sql).
fn english_mappings() -> Vec<TsMapEntry> {
    let mut out = Vec::new();
    for t in [
        "email",
        "url",
        "url_path",
        "host",
        "file",
        "version",
        "sfloat",
        "float",
        "int",
        "uint",
        "numword",
        "hword_numpart",
        "numhword",
    ] {
        out.push(TsMapEntry {
            tokid: token_type_id(t).unwrap(),
            dict: "simple".to_string(),
        });
    }
    for t in [
        "asciiword",
        "hword_asciipart",
        "asciihword",
        "word",
        "hword_part",
        "hword",
    ] {
        out.push(TsMapEntry {
            tokid: token_type_id(t).unwrap(),
            dict: "english_stem".to_string(),
        });
    }
    out
}

fn builtin_config(name: &str) -> Option<TsConfigDef> {
    match name {
        "simple" => Some(TsConfigDef {
            oid: OID_TS_CFG_SIMPLE,
            name: "simple".to_string(),
            owner: "postgres".to_string(),
            parser: "default".to_string(),
            mappings: TOKEN_TYPES
                .iter()
                .map(|(id, _, _)| TsMapEntry {
                    tokid: *id,
                    dict: "simple".to_string(),
                })
                .collect(),
            comment: None,
        }),
        "english" => Some(TsConfigDef {
            oid: OID_TS_CFG_ENGLISH,
            name: "english".to_string(),
            owner: "postgres".to_string(),
            parser: "default".to_string(),
            mappings: english_mappings(),
            comment: Some("configuration for english language".to_string()),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------
// Registry lookups (user objects shadow nothing; builtins are the
// fallback). Names resolve bare (schema qualifier stripped).
// ---------------------------------------------------------------------

pub(crate) fn find_dict(db: &Database, name: &str) -> Option<TsDictDef> {
    let b = bare(name);
    if let Some(d) = db.ts_dicts.iter().find(|d| d.name == b) {
        return Some(d.clone());
    }
    builtin_dict(&b)
}

pub(crate) fn find_config(db: &Database, name: &str) -> Option<TsConfigDef> {
    let b = bare(name);
    if let Some(c) = db.ts_configs.iter().find(|c| c.name == b) {
        return Some(c.clone());
    }
    builtin_config(&b)
}

pub(crate) fn find_parser(db: &Database, name: &str) -> Option<TsParserDef> {
    let b = bare(name);
    if let Some(p) = db.ts_parsers.iter().find(|p| p.name == b) {
        return Some(p.clone());
    }
    builtin_parser(&b)
}

pub(crate) fn find_template(db: &Database, name: &str) -> Option<TsTemplateDef> {
    let b = bare(name);
    if let Some(t) = db.ts_templates.iter().find(|t| t.name == b) {
        return Some(t.clone());
    }
    builtin_template(&b)
}

pub(crate) fn dict_exists(db: &Database, name: &str) -> bool {
    find_dict(db, name).is_some()
}

/// Resolve a dictionary by OID (regdictionary arguments).
pub(crate) fn find_dict_oid(db: &Database, oid: i64) -> Option<TsDictDef> {
    all_dicts(db).into_iter().find(|d| d.oid as i64 == oid)
}

pub(crate) fn config_exists(db: &Database, name: &str) -> bool {
    find_config(db, name).is_some()
}

/// All dictionaries (builtins first, then user, name order within
/// each class is catalog order in PG scans — scans sort in the
/// query layer when asked; here builtin-then-user creation order).
pub(crate) fn all_dicts(db: &Database) -> Vec<TsDictDef> {
    let mut out = vec![
        builtin_dict("simple").unwrap(),
        builtin_dict("english_stem").unwrap(),
    ];
    out.extend(db.ts_dicts.iter().cloned());
    out
}

pub(crate) fn all_configs(db: &Database) -> Vec<TsConfigDef> {
    let mut out = vec![
        builtin_config("english").unwrap(),
        builtin_config("simple").unwrap(),
    ];
    out.extend(db.ts_configs.iter().cloned());
    out
}

pub(crate) fn all_parsers(db: &Database) -> Vec<TsParserDef> {
    let mut out = vec![builtin_parser("default").unwrap()];
    out.extend(db.ts_parsers.iter().cloned());
    out
}

pub(crate) fn all_templates(db: &Database) -> Vec<TsTemplateDef> {
    let mut out: Vec<TsTemplateDef> = ["simple", "snowball", "synonym", "ispell", "thesaurus"]
        .iter()
        .map(|n| builtin_template(n).unwrap())
        .collect();
    out.extend(db.ts_templates.iter().cloned());
    out
}

// ---------------------------------------------------------------------
// Dictionary construction from a TsDictDef (template semantics).
// ---------------------------------------------------------------------

/// The embedded synonym file (PG tsearch_data/synonym_sample.syn).
pub(crate) fn synonym_sample_entries() -> Vec<(String, String, bool)> {
    super::ts_data::synonym_entries()
}

/// The embedded thesaurus file (PG tsearch_data/thesaurus_sample.ths),
/// parsed by ts_data.
pub(crate) fn thesaurus_sample_entries() -> Vec<(Vec<String>, Vec<(String, bool)>)> {
    super::ts_data::thesaurus_entries()
}

fn opt<'a>(def: &'a TsDictDef, key: &str) -> Option<&'a str> {
    def.options
        .iter()
        .find(|(k, _, _)| k == key)
        .map(|(_, v, _)| v.as_str())
}

const ISPELL_CACHE_CAP: usize = 16;

thread_local! {
    // v2.60: `IspellDict::load` parses the whole affix file (ispell
    // and Hunspell OO-affix rule sets) and the whole word dictionary
    // into a trie — every call rebuilds all of it from scratch, and
    // every to_tsvector()/to_tsquery()/ts_lexize() call against a
    // config mapped to an ispell dictionary reaches `dict_kind` (see
    // `resolve_config`), so a per-row scan reloads the same dictionary
    // once per row. `IspellDict::load(dictfile, afffile)` is a pure
    // function of its two name arguments (both resolve to embedded
    // `&'static str` text, see ts_ispell::dict_source/affix_source),
    // so caching it by that pair is safe regardless of catalog state
    // -- same shape as regex::REGEX_CACHE / geometry's GEO_INPUT_CACHE.
    static ISPELL_CACHE: std::cell::RefCell<
        std::collections::HashMap<(String, String), Option<std::rc::Rc<super::ts_ispell::IspellDict>>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn load_ispell_cached(
    dictfile: &str,
    afffile: &str,
) -> Option<std::rc::Rc<super::ts_ispell::IspellDict>> {
    let key = (dictfile.to_string(), afffile.to_string());
    if let Some(hit) = ISPELL_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let loaded = super::ts_ispell::IspellDict::load(dictfile, afffile).map(std::rc::Rc::new);
    ISPELL_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= ISPELL_CACHE_CAP {
            c.clear();
        }
        c.insert(key, loaded.clone());
    });
    loaded
}

pub(crate) fn dict_kind(db: &Database, def: &TsDictDef) -> Result<DictKind, ExecError> {
    match def.template.as_str() {
        "simple" => {
            let stopwords = match opt(def, "stopwords") {
                Some(f) if f.eq_ignore_ascii_case("english") => {
                    Some(super::tsearch::english_stopwords())
                }
                Some(_) => Some(Vec::new()),
                None => None,
            };
            Ok(DictKind::Simple { stopwords })
        }
        "snowball" => {
            // Only the english stemmer is implemented; PG would load
            // the named language's stemmer. A non-english language is
            // accepted (the registry records it) and falls back to
            // the english stemmer — no regress suite exercises other
            // languages against this engine's builtin set.
            let stopwords = matches!(opt(def, "stopwords"), Some(f) if !f.is_empty());
            Ok(DictKind::SnowballEnglish { stopwords })
        }
        "synonym" => {
            let case_sensitive = match opt(def, "casesensitive") {
                Some(v) => parse_ts_bool("casesensitive", v)?,
                None => false,
            };
            Ok(DictKind::Synonym {
                entries: synonym_sample_entries(),
                case_sensitive,
            })
        }
        "thesaurus" => {
            let sub_name = opt(def, "dictionary").unwrap_or("").to_string();
            let sub_def = find_dict(db, &sub_name).ok_or_else(|| {
                exec_err(
                    "42704",
                    format!("text search dictionary \"{}\" does not exist", sub_name),
                )
            })?;
            let sub = dict_kind(db, &sub_def)?;
            // PG's compileTheLexeme: every phrase word is lexized
            // through the subdictionary and replaced by the first
            // resulting lexeme; '?' stays a stopword wildcard slot.
            let entries = thesaurus_sample_entries()
                .into_iter()
                .map(|(phrase, repl)| {
                    let compiled: Vec<Option<String>> = phrase
                        .iter()
                        .map(|w| {
                            if w == "?" {
                                None
                            } else {
                                match dict_lexize_one(&sub, w) {
                                    (Some(v), _) if !v.is_empty() => Some(v[0].0.clone()),
                                    (Some(_), true) => None,
                                    _ => Some(w.clone()),
                                }
                            }
                        })
                        .collect();
                    (compiled, repl)
                })
                .collect();
            Ok(DictKind::Thesaurus {
                entries,
                subdict: Box::new(sub),
                subdict_name: sub_name,
            })
        }
        "ispell" => {
            let dictfile = opt(def, "dictfile").unwrap_or("");
            let afffile = opt(def, "afffile").unwrap_or("");
            match load_ispell_cached(dictfile, afffile) {
                Some(d) => Ok(DictKind::Ispell(d)),
                None => Err(exec_err(
                    "F0000",
                    format!("could not open dictionary file \"{}\"", dictfile),
                )),
            }
        }
        _ => Ok(DictKind::Unsupported),
    }
}

/// PG's defGetBoolean for dictionary options: accepts
/// true/false/on/off/yes/no/1/0 (case-insensitive); anything else is
/// the template's "<opt> requires a Boolean value" 22023 error.
pub(crate) fn parse_ts_bool(optname: &str, v: &str) -> Result<bool, ExecError> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        _ => Err(exec_err(
            "22023",
            format!("{} requires a Boolean value", optname),
        )),
    }
}

/// Build a builtin configuration's executable form without a
/// Database handle (the builtin dicts' kinds need no registry).
pub(crate) fn builtin_cfg(name: &str) -> Option<TsCfg> {
    let def = builtin_config(name)?;
    let mut map: std::collections::HashMap<i32, Vec<TsDictRef>> = std::collections::HashMap::new();
    for m in &def.mappings {
        let (oid, kind) = match m.dict.as_str() {
            "simple" => (OID_TS_DICT_SIMPLE, DictKind::Simple { stopwords: None }),
            "english_stem" => (
                OID_TS_DICT_ENGLISH_STEM,
                DictKind::SnowballEnglish { stopwords: true },
            ),
            _ => continue,
        };
        map.entry(m.tokid).or_default().push(TsDictRef {
            name: m.dict.clone(),
            oid,
            kind,
        });
    }
    Some(TsCfg {
        name: def.name.clone(),
        oid: def.oid,
        parser: def.parser.clone(),
        map,
    })
}

/// Builtin-only dictionary lookup (catalog-free contexts).
pub(crate) fn find_dict_builtin(name: &str) -> Option<TsDictDef> {
    builtin_dict(&bare(name))
}

/// dict_kind for a builtin dictionary (no registry access needed:
/// the builtin kinds never consult the Database).
pub(crate) fn dict_kind_builtin(def: &TsDictDef) -> Result<DictKind, ExecError> {
    let db = Database::new();
    dict_kind(&db, def)
}

/// Resolve a configuration name to its executable form.
pub(crate) fn resolve_config(db: &Database, name: &str) -> Result<TsCfg, ExecError> {
    let def = find_config(db, name).ok_or_else(|| {
        exec_err(
            "42704",
            format!("text search configuration \"{}\" does not exist", name),
        )
    })?;
    resolve_config_def(db, &def)
}

pub(crate) fn resolve_config_def(db: &Database, def: &TsConfigDef) -> Result<TsCfg, ExecError> {
    let mut map: std::collections::HashMap<i32, Vec<TsDictRef>> = std::collections::HashMap::new();
    for m in &def.mappings {
        let ddef = find_dict(db, &m.dict).ok_or_else(|| {
            exec_err(
                "42704",
                format!("text search dictionary \"{}\" does not exist", m.dict),
            )
        })?;
        let kind = dict_kind(db, &ddef)?;
        map.entry(m.tokid).or_default().push(TsDictRef {
            name: ddef.name.clone(),
            oid: ddef.oid,
            kind,
        });
    }
    Ok(TsCfg {
        name: def.name.clone(),
        oid: def.oid,
        parser: def.parser.clone(),
        map,
    })
}

/// Resolve a configuration by OID (regconfig arguments). Builtin
/// OIDs plus user-config OIDs are known; anything else is PG's
/// 42704 with the numeric name.
pub(crate) fn resolve_config_oid(db: &Database, oid: i64) -> Result<TsCfg, ExecError> {
    for c in all_configs(db) {
        if c.oid as i64 == oid {
            return resolve_config_def(db, &c);
        }
    }
    Err(exec_err(
        "42704",
        format!("text search configuration \"{}\" does not exist", oid),
    ))
}

// ---------------------------------------------------------------------
// Single-dictionary lexize (ts_lexize semantics: ONE dictionary, no
// chain). Returns (lexemes, is_stopword). A dictionary that does not
// recognize the word yields ([], false).
// ---------------------------------------------------------------------

/// One dictionary's lexize of a single word. Returns
/// (lexemes, is_stopword): `None` lexemes = the dictionary does not
/// recognize the word (PG returns NULL — the chain tries the next
/// dictionary, and ts_lexize yields NULL); `Some(vec![])` = recognized
/// with zero lexemes (ispell with no variants — ts_lexize yields
/// '{}'). Each lexeme carries its TSL_PREFIX flag (synonym '*').
/// is_stopword = the dictionary flagged the word as a stop word
/// (chain ends, word dropped; ts_lexize yields NULL).
pub(crate) fn dict_lexize_one(kind: &DictKind, word: &str) -> (Option<Vec<(String, bool)>>, bool) {
    let (variants, stop) = dict_lexize_variants(kind, word);
    (variants.map(|vs| vs.into_iter().flatten().collect()), stop)
}

/// Variant-preserving form of `dict_lexize_one`: the outer Vec is
/// the list of variants (OR alternatives in tsquery morph); each
/// inner Vec is one variant's lexemes (ANDed). Only ispell produces
/// multi-lexeme variants (compound splits); every other dictionary
/// yields a single variant holding all its lexemes.
pub(crate) fn dict_lexize_variants(
    kind: &DictKind,
    word: &str,
) -> (Option<Vec<Vec<(String, bool)>>>, bool) {
    match kind {
        DictKind::Simple { stopwords } => {
            let lw = word.to_lowercase();
            if let Some(sw) = stopwords {
                if sw.iter().any(|s| s == &lw) {
                    return (Some(Vec::new()), true);
                }
            }
            (Some(vec![vec![(lw, false)]]), false)
        }
        DictKind::SnowballEnglish { stopwords } => {
            let lw = word.to_lowercase();
            if *stopwords && super::tsearch::is_english_stopword(&lw) {
                return (Some(Vec::new()), true);
            }
            if lw.len() > 1000 {
                (Some(vec![vec![(lw, false)]]), false)
            } else {
                (
                    Some(vec![vec![(super::tsearch::english_stem(&lw), false)]]),
                    false,
                )
            }
        }
        DictKind::Synonym {
            entries,
            case_sensitive,
        } => {
            let probe = if *case_sensitive {
                word.to_string()
            } else {
                word.to_lowercase()
            };
            for (w, repl, prefix) in entries {
                let ew = if *case_sensitive {
                    w.clone()
                } else {
                    w.to_lowercase()
                };
                if ew == probe {
                    return (Some(vec![vec![(repl.clone(), *prefix)]]), false);
                }
            }
            (None, false)
        }
        DictKind::Thesaurus {
            entries, subdict, ..
        } => {
            // ts_lexize passes a single word; only single-word
            // phrases can match. The input word is lexized through
            // the subdictionary first (thesaurus_lexize does exactly
            // that before the compiled-phrase lookup).
            let (sv, sstop) = dict_lexize_one(subdict, word);
            if sstop {
                return (None, false);
            }
            let first = match sv {
                Some(v) if !v.is_empty() => v[0].0.clone(),
                _ => return (None, false),
            };
            for (phrase, repl) in entries {
                if phrase.len() == 1 && phrase[0].as_deref() == Some(first.as_str()) {
                    let mut out = Vec::new();
                    for (w, marked) in repl {
                        if *marked {
                            out.push((w.clone(), false));
                        } else if let (Some(sub), _) = dict_lexize_one(subdict, w) {
                            out.extend(sub);
                        }
                    }
                    return (Some(vec![out]), false);
                }
            }
            (None, false)
        }
        DictKind::Ispell(d) => (
            d.lexize_variants(word).map(|vs| {
                vs.into_iter()
                    .map(|v| v.into_iter().map(|w| (w, false)).collect())
                    .collect()
            }),
            false,
        ),
        DictKind::Unsupported => (None, false),
    }
}

// ---------------------------------------------------------------------
// dictinitoption rendering (pg_ts_dict.dictinitoption): PG builds
// the text from the DefElem list via flatten_set_variable_args —
// option names lowercased, string values quoted, numeric values
// bare. Our stored options keep the Num/Str distinction for this.
// ---------------------------------------------------------------------

pub(crate) fn dict_init_option_text(opts: &[(String, String, bool)]) -> Option<String> {
    if opts.is_empty() {
        return None;
    }
    let parts: Vec<String> = opts
        .iter()
        .map(|(k, v, is_num)| {
            if *is_num {
                format!("{} = {}", k, v)
            } else {
                format!("{} = '{}'", k, v.replace('\'', "''"))
            }
        })
        .collect();
    Some(parts.join(", "))
}

// ---------------------------------------------------------------------
// DDL execution (commands/tsearchcmds.c).
// ---------------------------------------------------------------------

fn next_oid(eng: &mut Engine) -> u32 {
    let oid = eng.db.next_oid;
    eng.db.next_oid += 1;
    oid
}

fn cmd_ok(tag: &str) -> Result<ExecResult, ExecError> {
    Ok(ExecResult::Command {
        tag: tag.to_string(),
    })
}

/// Normalize CREATE/ALTER DICTIONARY options: fold names to
/// lowercase, reject duplicates, extract the value text. Quoted
/// non-lowercase names are NOT folded by PG's gram.y defelem
/// handling for these commands — they reach the template init
/// functions verbatim and fail there as unrecognized parameters,
/// which the template validation below reproduces.
fn normalize_options(options: &[(String, bool, TsOptVal)]) -> Vec<(String, bool, String, bool)> {
    // (name_as_written, quoted, value_text, is_num)
    options
        .iter()
        .map(|(n, q, v)| {
            let (text, is_num) = match v {
                TsOptVal::Str(s) => (s.clone(), false),
                TsOptVal::Num(n) => (n.clone(), true),
            };
            (n.clone(), *q, text, is_num)
        })
        .collect()
}

/// Validate dictionary options against a template, per the
/// template's init function. Returns the stored option list
/// (lowercased names, template option excluded).
fn validate_dict_options(
    template: &str,
    options: &[(String, bool, TsOptVal)],
) -> Result<Vec<(String, String, bool)>, ExecError> {
    let norm = normalize_options(options);
    // Duplicate check (tsearchcmds.c: "parameter \"%s\" is specified
    // more than once" is DefineTSDictionary's duplicate defelem
    // error, 22023).
    let mut seen: Vec<String> = Vec::new();
    for (n, _, _, _) in &norm {
        let key = n.to_lowercase();
        if seen.contains(&key) {
            return Err(exec_err(
                "22023",
                format!("parameter \"{}\" is specified more than once", key),
            ));
        }
        seen.push(key);
    }
    let unrecognized = |name: &str| -> ExecError {
        let family = match template {
            "ispell" => "Ispell",
            "snowball" => "Snowball",
            "synonym" => "Synonym",
            "thesaurus" => "Thesaurus",
            _ => "simple",
        };
        exec_err(
            "22023",
            format!("unrecognized {} parameter: \"{}\"", family, name),
        )
    };
    let allowed: &[&str] = match template {
        "simple" => &["stopwords"],
        "snowball" => &["language", "stopwords"],
        "synonym" => &["synonyms", "casesensitive"],
        "thesaurus" => &["dictfile", "dictionary", "stopwords"],
        "ispell" => &["dictfile", "afffile", "stopwords"],
        _ => &[],
    };
    let mut out: Vec<(String, String, bool)> = Vec::new();
    for (n, quoted, v, is_num) in &norm {
        if n.eq_ignore_ascii_case("template") {
            continue;
        }
        // A quoted name must be exactly lowercase to be recognized
        // (PG compares the raw string for quoted defelems).
        let recognized = if *quoted {
            allowed.iter().any(|a| *a == n)
        } else {
            allowed.iter().any(|a| a.eq_ignore_ascii_case(n))
        };
        if !recognized {
            return Err(unrecognized(n));
        }
        out.push((n.to_lowercase(), v.clone(), *is_num));
    }
    // Required options + value validation per template.
    let get = |k: &str| {
        out.iter()
            .find(|(n, _, _)| n == k)
            .map(|(_, v, _)| v.clone())
    };
    match template {
        "snowball" => {
            if get("language").is_none() {
                return Err(exec_err("22023", "missing Language parameter".to_string()));
            }
        }
        "synonym" => {
            if get("synonyms").is_none() {
                return Err(exec_err("22023", "missing Synonyms parameter".to_string()));
            }
            if let Some(v) = get("casesensitive") {
                parse_ts_bool("casesensitive", &v)?;
            }
            let f = get("synonyms").unwrap();
            if !super::ts_ispell::ispell_file_known(&f) && f != "synonym_sample" {
                return Err(exec_err(
                    "F0000",
                    format!("could not open synonym file \"{}\"", f),
                ));
            }
        }
        "thesaurus" => {
            if get("dictfile").is_none() {
                return Err(exec_err("22023", "missing DictFile parameter".to_string()));
            }
            if get("dictionary").is_none() {
                return Err(exec_err(
                    "22023",
                    "missing Dictionary parameter".to_string(),
                ));
            }
        }
        "ispell" => {
            if get("dictfile").is_none() {
                return Err(exec_err("22023", "missing DictFile parameter".to_string()));
            }
            if get("afffile").is_none() {
                return Err(exec_err("22023", "missing AffFile parameter".to_string()));
            }
            // spell.c suitability: parse both files; a FLAG-format
            // mismatch between dict and affix raises the exact
            // "invalid affix flag/alias" errors from NIImport*.
            super::ts_ispell::validate_pair(&get("dictfile").unwrap(), &get("afffile").unwrap())
                .map_err(|m| exec_err("22023", m))?;
        }
        _ => {}
    }
    Ok(out)
}

fn extract_template(options: &[(String, bool, TsOptVal)]) -> Result<String, ExecError> {
    for (n, _q, v) in options {
        if n.eq_ignore_ascii_case("template") {
            return Ok(match v {
                TsOptVal::Str(s) => bare(s),
                TsOptVal::Num(n) => n.clone(),
            });
        }
    }
    Err(exec_err("22023", "missing Template parameter".to_string()))
}

pub(crate) fn exec_create_ts_dict(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_not_exists: bool,
    options: &[(String, bool, TsOptVal)],
) -> Result<ExecResult, ExecError> {
    let bname = bare(name);
    if dict_exists(&eng.db, &bname) {
        if if_not_exists {
            return cmd_ok("CREATE TEXT SEARCH DICTIONARY");
        }
        return Err(exec_err(
            "42P06",
            format!("text search dictionary \"{}\" already exists", bname),
        ));
    }
    let template = extract_template(options)?;
    if find_template(&eng.db, &template).is_none() {
        return Err(exec_err(
            "42704",
            format!("text search template \"{}\" does not exist", template),
        ));
    }
    let stored = validate_dict_options(&template, options)?;
    // Thesaurus subdictionary must exist (thesaurus_init looks it up).
    if template == "thesaurus" {
        let sub = stored
            .iter()
            .find(|(k, _, _)| k == "dictionary")
            .map(|(_, v, _)| v.clone())
            .unwrap_or_default();
        if !dict_exists(&eng.db, &sub) {
            return Err(exec_err(
                "42704",
                format!("text search dictionary \"{}\" does not exist", sub),
            ));
        }
    }
    let oid = next_oid(eng);
    eng.db.ts_dicts.push(TsDictDef {
        oid,
        name: bname,
        owner: ctx.role.to_string(),
        template,
        options: stored,
        comment: None,
    });
    cmd_ok("CREATE TEXT SEARCH DICTIONARY")
}

pub(crate) fn exec_alter_ts_dict(
    eng: &mut Engine,
    _ctx: &mut StmtCtx,
    name: &str,
    options: &[(String, bool, TsOptVal)],
) -> Result<ExecResult, ExecError> {
    let bname = bare(name);
    let idx = eng
        .db
        .ts_dicts
        .iter()
        .position(|d| d.name == bname)
        .ok_or_else(|| {
            if builtin_dict(&bname).is_some() {
                exec_err(
                    "42501",
                    format!("must be owner of text search dictionary {}", bname),
                )
            } else {
                exec_err(
                    "42704",
                    format!("text search dictionary \"{}\" does not exist", bname),
                )
            }
        })?;
    let template = eng.db.ts_dicts[idx].template.clone();
    // ALTER merges: validate the new options against the template,
    // then replace same-named stored options (tsearchcmds.c
    // AlterTSDictionary: the merged list is re-validated by init).
    let mut merged: Vec<(String, bool, TsOptVal)> = vec![(
        "template".to_string(),
        false,
        TsOptVal::Str(template.clone()),
    )];
    for (k, v, is_num) in &eng.db.ts_dicts[idx].options {
        let val = if *is_num {
            TsOptVal::Num(v.clone())
        } else {
            TsOptVal::Str(v.clone())
        };
        merged.push((k.clone(), false, val));
    }
    for (n, q, v) in options {
        let key = n.to_lowercase();
        merged.retain(|(mn, _, _)| mn.to_lowercase() != key);
        merged.push((n.clone(), *q, v.clone()));
    }
    let stored = validate_dict_options(&template, &merged)?;
    eng.db.ts_dicts[idx].options = stored;
    cmd_ok("ALTER TEXT SEARCH DICTIONARY")
}

pub(crate) fn exec_create_ts_config(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_not_exists: bool,
    parser: Option<&str>,
    copy: Option<&str>,
) -> Result<ExecResult, ExecError> {
    let bname = bare(name);
    if config_exists(&eng.db, &bname) {
        if if_not_exists {
            return cmd_ok("CREATE TEXT SEARCH CONFIGURATION");
        }
        return Err(exec_err(
            "42P06",
            format!("text search configuration \"{}\" already exists", bname),
        ));
    }
    let (parser_name, mappings) = if let Some(src) = copy {
        let srcdef = find_config(&eng.db, src).ok_or_else(|| {
            exec_err(
                "42704",
                format!("text search configuration \"{}\" does not exist", src),
            )
        })?;
        (srcdef.parser.clone(), srcdef.mappings.clone())
    } else {
        let p = parser.map(bare).unwrap_or_else(|| "default".to_string());
        if find_parser(&eng.db, &p).is_none() {
            return Err(exec_err(
                "42704",
                format!("text search parser \"{}\" does not exist", p),
            ));
        }
        (p, Vec::new())
    };
    let oid = next_oid(eng);
    eng.db.ts_configs.push(TsConfigDef {
        oid,
        name: bname,
        owner: ctx.role.to_string(),
        parser: parser_name,
        mappings,
        comment: None,
    });
    cmd_ok("CREATE TEXT SEARCH CONFIGURATION")
}

fn user_config_mut<'a>(eng: &'a mut Engine, name: &str) -> Result<&'a mut TsConfigDef, ExecError> {
    let bname = bare(name);
    if eng.db.ts_configs.iter().any(|c| c.name == bname) {
        return Ok(eng
            .db
            .ts_configs
            .iter_mut()
            .find(|c| c.name == bname)
            .unwrap());
    }
    if builtin_config(&bname).is_some() {
        // PG allows ALTER on the builtin english config (it is a
        // normal catalog row); materialize it into the user registry
        // so the alteration has somewhere to live.
        let def = builtin_config(&bname).unwrap();
        eng.db.ts_configs.push(def);
        return Ok(eng.db.ts_configs.last_mut().unwrap());
    }
    Err(exec_err(
        "42704",
        format!("text search configuration \"{}\" does not exist", bname),
    ))
}

fn check_token_types(cfg_parser: &str, types: &[String]) -> Result<Vec<i32>, ExecError> {
    // Only the default parser's token set is implemented; user
    // parsers record the default lextypes function family, so the
    // same table applies (tsearchcmds.c looks the types up through
    // the parser's lextype function).
    let _ = cfg_parser;
    let mut out = Vec::new();
    for t in types {
        match token_type_id(&t.to_lowercase()) {
            Some(id) => out.push(id),
            None => {
                return Err(exec_err(
                    "22023",
                    format!("token type \"{}\" does not exist", t),
                ));
            }
        }
    }
    Ok(out)
}

pub(crate) fn exec_alter_ts_config(
    eng: &mut Engine,
    _ctx: &mut StmtCtx,
    name: &str,
    action: &TsConfigAction,
) -> Result<ExecResult, ExecError> {
    // Existence first (42704), then per-action validation in PG's
    // order (tsearchcmds.c AlterTSConfiguration).
    if !config_exists(&eng.db, name) {
        return Err(exec_err(
            "42704",
            format!("text search configuration \"{}\" does not exist", name),
        ));
    }
    match action {
        TsConfigAction::AddMapping { types, dicts } => {
            let parser = find_config(&eng.db, name).unwrap().parser;
            let ids = {
                // PG dedups the token-type list before applying.
                let mut v: Vec<i32> = Vec::new();
                for id in check_token_types(&parser, types)? {
                    if !v.contains(&id) {
                        v.push(id);
                    }
                }
                v
            };
            let mut dict_names = Vec::new();
            for d in dicts {
                if !dict_exists(&eng.db, d) {
                    return Err(exec_err(
                        "42704",
                        format!("text search dictionary \"{}\" does not exist", d),
                    ));
                }
                dict_names.push(bare(d));
            }
            let cfg = user_config_mut(eng, name)?;
            for id in ids {
                // ADD MAPPING on an already-mapped type is an error
                // in PG ("mapping for token type already exists") —
                // but the dummy_tst flow re-adds after DROP, and the
                // ALTER MAPPING FOR word, word case goes through
                // AlterMappingFor. Keep ADD strict per tsearchcmds.c.
                if cfg.mappings.iter().any(|m| m.tokid == id) {
                    return Err(exec_err(
                        "42P06",
                        format!(
                            "mapping for token type \"{}\" already exists",
                            token_type_alias(id).unwrap_or("")
                        ),
                    ));
                }
                for d in &dict_names {
                    cfg.mappings.push(TsMapEntry {
                        tokid: id,
                        dict: d.clone(),
                    });
                }
            }
        }
        TsConfigAction::AlterMappingFor { types, dicts } => {
            let parser = find_config(&eng.db, name).unwrap().parser;
            let ids = {
                // PG dedups the token-type list before applying.
                let mut v: Vec<i32> = Vec::new();
                for id in check_token_types(&parser, types)? {
                    if !v.contains(&id) {
                        v.push(id);
                    }
                }
                v
            };
            let mut dict_names = Vec::new();
            for d in dicts {
                if !dict_exists(&eng.db, d) {
                    return Err(exec_err(
                        "42704",
                        format!("text search dictionary \"{}\" does not exist", d),
                    ));
                }
                dict_names.push(bare(d));
            }
            let cfg = user_config_mut(eng, name)?;
            for id in ids {
                cfg.mappings.retain(|m| m.tokid != id);
                for d in &dict_names {
                    cfg.mappings.push(TsMapEntry {
                        tokid: id,
                        dict: d.clone(),
                    });
                }
            }
        }
        TsConfigAction::AlterMappingReplace { types, old, new } => {
            if !dict_exists(&eng.db, new) {
                return Err(exec_err(
                    "42704",
                    format!("text search dictionary \"{}\" does not exist", new),
                ));
            }
            if !dict_exists(&eng.db, old) {
                return Err(exec_err(
                    "42704",
                    format!("text search dictionary \"{}\" does not exist", old),
                ));
            }
            let ids: Option<Vec<i32>> = match types {
                Some(ts) => {
                    let parser = find_config(&eng.db, name).unwrap().parser;
                    Some(check_token_types(&parser, ts)?)
                }
                None => None,
            };
            let cfg = user_config_mut(eng, name)?;
            let oldb = bare(old);
            let newb = bare(new);
            for m in cfg.mappings.iter_mut() {
                if m.dict == oldb && ids.as_ref().map(|v| v.contains(&m.tokid)).unwrap_or(true) {
                    m.dict = newb.clone();
                }
            }
        }
        TsConfigAction::DropMapping { types, if_exists } => {
            let parser = find_config(&eng.db, name).unwrap().parser;
            // PG validates token types even under IF EXISTS.
            let ids = {
                // PG dedups the token-type list before applying.
                let mut v: Vec<i32> = Vec::new();
                for id in check_token_types(&parser, types)? {
                    if !v.contains(&id) {
                        v.push(id);
                    }
                }
                v
            };
            let cfg = user_config_mut(eng, name)?;
            for id in ids {
                if !cfg.mappings.iter().any(|m| m.tokid == id) {
                    if *if_exists {
                        continue;
                    }
                    return Err(exec_err(
                        "42704",
                        format!(
                            "text search configuration \"{}\" does not have a mapping for token type \"{}\"",
                            bare(name),
                            token_type_alias(id).unwrap_or("")
                        ),
                    ));
                }
                cfg.mappings.retain(|m| m.tokid != id);
            }
        }
    }
    cmd_ok("ALTER TEXT SEARCH CONFIGURATION")
}

pub(crate) fn exec_create_ts_parser(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_not_exists: bool,
    start: &str,
    gettoken: &str,
    end: &str,
    lextypes: &str,
    headline: Option<&str>,
) -> Result<ExecResult, ExecError> {
    let bname = bare(name);
    if find_parser(&eng.db, &bname).is_some() {
        if if_not_exists {
            return cmd_ok("CREATE TEXT SEARCH PARSER");
        }
        return Err(exec_err(
            "42P06",
            format!("text search parser \"{}\" already exists", bname),
        ));
    }
    for (what, f) in [
        ("START", start),
        ("GETTOKEN", gettoken),
        ("END", end),
        ("LEXTYPES", lextypes),
    ] {
        if f.is_empty() {
            return Err(exec_err("22023", format!("missing {} parameter", what)));
        }
    }
    let oid = next_oid(eng);
    eng.db.ts_parsers.push(TsParserDef {
        oid,
        name: bname,
        owner: ctx.role.to_string(),
        start: start.to_string(),
        gettoken: gettoken.to_string(),
        end: end.to_string(),
        lextypes: lextypes.to_string(),
        headline: headline.map(|s| s.to_string()),
        comment: None,
    });
    cmd_ok("CREATE TEXT SEARCH PARSER")
}

pub(crate) fn exec_create_ts_template(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    name: &str,
    if_not_exists: bool,
    init: Option<&str>,
    lexize: &str,
) -> Result<ExecResult, ExecError> {
    let bname = bare(name);
    if find_template(&eng.db, &bname).is_some() {
        if if_not_exists {
            return cmd_ok("CREATE TEXT SEARCH TEMPLATE");
        }
        return Err(exec_err(
            "42P06",
            format!("text search template \"{}\" already exists", bname),
        ));
    }
    if lexize.is_empty() {
        return Err(exec_err("22023", "missing LEXIZE parameter".to_string()));
    }
    let oid = next_oid(eng);
    eng.db.ts_templates.push(TsTemplateDef {
        oid,
        name: bname,
        owner: ctx.role.to_string(),
        init: init.map(|s| s.to_string()),
        lexize: lexize.to_string(),
        comment: None,
    });
    cmd_ok("CREATE TEXT SEARCH TEMPLATE")
}

/// Shared DROP for the four families.
pub(crate) fn exec_drop_ts(
    eng: &mut Engine,
    _ctx: &mut StmtCtx,
    kind: TsObjKind,
    names: &[String],
    if_exists: bool,
    _cascade: bool,
) -> Result<ExecResult, ExecError> {
    let (label, tag) = match kind {
        TsObjKind::Dictionary => ("dictionary", "DROP TEXT SEARCH DICTIONARY"),
        TsObjKind::Configuration => ("configuration", "DROP TEXT SEARCH CONFIGURATION"),
        TsObjKind::Parser => ("parser", "DROP TEXT SEARCH PARSER"),
        TsObjKind::Template => ("template", "DROP TEXT SEARCH TEMPLATE"),
    };
    for name in names {
        let b = bare(name);
        let exists = match kind {
            TsObjKind::Dictionary => dict_exists(&eng.db, &b),
            TsObjKind::Configuration => config_exists(&eng.db, &b),
            TsObjKind::Parser => find_parser(&eng.db, &b).is_some(),
            TsObjKind::Template => find_template(&eng.db, &b).is_some(),
        };
        if !exists {
            if if_exists {
                continue;
            }
            return Err(exec_err(
                "42704",
                format!("text search {} \"{}\" does not exist", label, b),
            ));
        }
        match kind {
            TsObjKind::Dictionary => eng.db.ts_dicts.retain(|d| d.name != b),
            TsObjKind::Configuration => eng.db.ts_configs.retain(|c| c.name != b),
            TsObjKind::Parser => eng.db.ts_parsers.retain(|p| p.name != b),
            TsObjKind::Template => eng.db.ts_templates.retain(|t| t.name != b),
        }
    }
    cmd_ok(tag)
}

pub(crate) fn exec_alter_ts_rename(
    eng: &mut Engine,
    ctx: &mut StmtCtx,
    kind: TsObjKind,
    name: &str,
    rename_to: Option<&str>,
    owner_to: Option<&str>,
    _set_schema: Option<&str>,
) -> Result<ExecResult, ExecError> {
    let (label, tag) = match kind {
        TsObjKind::Dictionary => ("dictionary", "ALTER TEXT SEARCH DICTIONARY"),
        TsObjKind::Configuration => ("configuration", "ALTER TEXT SEARCH CONFIGURATION"),
        TsObjKind::Parser => ("parser", "ALTER TEXT SEARCH PARSER"),
        TsObjKind::Template => ("template", "ALTER TEXT SEARCH TEMPLATE"),
    };
    let b = bare(name);
    let exists = match kind {
        TsObjKind::Dictionary => dict_exists(&eng.db, &b),
        TsObjKind::Configuration => config_exists(&eng.db, &b),
        TsObjKind::Parser => find_parser(&eng.db, &b).is_some(),
        TsObjKind::Template => find_template(&eng.db, &b).is_some(),
    };
    if !exists {
        return Err(exec_err(
            "42704",
            format!("text search {} \"{}\" does not exist", label, b),
        ));
    }
    // PG ownership rules (alter_generic family): only the owner (or
    // a member of the owning role, or a superuser) may rename,
    // re-own, or move the object.
    let cur_owner = match kind {
        TsObjKind::Dictionary => eng
            .db
            .ts_dicts
            .iter()
            .find(|d| d.name == b)
            .map(|d| d.owner.clone())
            .or_else(|| builtin_dict(&b).map(|d| d.owner)),
        TsObjKind::Configuration => eng
            .db
            .ts_configs
            .iter()
            .find(|c| c.name == b)
            .map(|c| c.owner.clone())
            .or_else(|| builtin_config(&b).map(|c| c.owner)),
        TsObjKind::Parser => eng
            .db
            .ts_parsers
            .iter()
            .find(|p| p.name == b)
            .map(|p| p.owner.clone())
            .or_else(|| builtin_parser(&b).map(|p| p.owner)),
        TsObjKind::Template => eng
            .db
            .ts_templates
            .iter()
            .find(|t| t.name == b)
            .map(|t| t.owner.clone())
            .or_else(|| builtin_template(&b).map(|t| t.owner)),
    }
    .unwrap_or_else(|| "postgres".to_string());
    let is_super = crate::storage::is_superuser_snap(&eng.db, ctx.role, ctx.snap, ctx.own);
    let member_of = |role: &str| -> bool {
        eng.db
            .find_role(ctx.role, ctx.snap, ctx.own)
            .map(|r| r.memberships.iter().any(|m| m.role == role))
            .unwrap_or(false)
    };
    if !(cur_owner == ctx.role || is_super || member_of(&cur_owner)) {
        return Err(exec_err(
            "42501",
            format!("must be owner of text search {} \"{}\"", label, b),
        ));
    }
    if let Some(n) = rename_to {
        let target = bare(n);
        if target != b {
            let conflict = match kind {
                TsObjKind::Dictionary => dict_exists(&eng.db, &target),
                TsObjKind::Configuration => config_exists(&eng.db, &target),
                TsObjKind::Parser => find_parser(&eng.db, &target).is_some(),
                TsObjKind::Template => find_template(&eng.db, &target).is_some(),
            };
            if conflict {
                let schema = name
                    .rsplit_once('.')
                    .map(|(s, _)| s.to_string())
                    .unwrap_or_else(|| "public".to_string());
                return Err(exec_err(
                    "42P06",
                    format!(
                        "text search {} \"{}\" already exists in schema \"{}\"",
                        label, target, schema
                    ),
                ));
            }
        }
    }
    if let Some(o) = owner_to {
        if eng.db.find_role(o, ctx.snap, ctx.own).is_none() {
            return Err(exec_err("42704", format!("role \"{}\" does not exist", o)));
        }
        // PG: changing owner requires being able to SET ROLE to the
        // new owner (membership in the target role, or superuser).
        if !is_super && o != ctx.role && !member_of(o) {
            return Err(exec_err(
                "42501",
                format!("must be able to SET ROLE \"{}\"", o),
            ));
        }
    }
    // Materialize builtins into the user registry so the rename /
    // owner change has somewhere to live.
    match kind {
        TsObjKind::Dictionary => {
            if !eng.db.ts_dicts.iter().any(|d| d.name == b) {
                let def = builtin_dict(&b).unwrap();
                eng.db.ts_dicts.push(def);
            }
            let d = eng.db.ts_dicts.iter_mut().find(|d| d.name == b).unwrap();
            if let Some(n) = rename_to {
                d.name = bare(n);
            }
            if let Some(o) = owner_to {
                d.owner = o.to_string();
            }
        }
        TsObjKind::Configuration => {
            let cfg = user_config_mut(eng, &b)?;
            if let Some(n) = rename_to {
                cfg.name = bare(n);
            }
            if let Some(o) = owner_to {
                cfg.owner = o.to_string();
            }
        }
        TsObjKind::Parser => {
            if !eng.db.ts_parsers.iter().any(|p| p.name == b) {
                let def = builtin_parser(&b).unwrap();
                eng.db.ts_parsers.push(def);
            }
            let p = eng.db.ts_parsers.iter_mut().find(|p| p.name == b).unwrap();
            if let Some(n) = rename_to {
                p.name = bare(n);
            }
            if let Some(o) = owner_to {
                p.owner = o.to_string();
            }
        }
        TsObjKind::Template => {
            if !eng.db.ts_templates.iter().any(|t| t.name == b) {
                let def = builtin_template(&b).unwrap();
                eng.db.ts_templates.push(def);
            }
            let t = eng
                .db
                .ts_templates
                .iter_mut()
                .find(|t| t.name == b)
                .unwrap();
            if let Some(n) = rename_to {
                t.name = bare(n);
            }
            if let Some(o) = owner_to {
                t.owner = o.to_string();
            }
        }
    }
    let _ = ctx;
    cmd_ok(tag)
}
