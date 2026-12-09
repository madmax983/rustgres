//! v2.60: TEXT-SEARCH DICTIONARY CLUSTER — CREATE/ALTER TEXT SEARCH
//! DICTIONARY/CONFIGURATION/PARSER/TEMPLATE DDL, the pg_ts_dict /
//! pg_ts_config / pg_ts_parser / pg_ts_template catalogs, dictionary
//! behavior in tsearch (ispell variants, thesaurus phrase positions,
//! synonym prefix marks), the PG legacy-CRC tsquery ordering, and
//! ts_stat's position-less entry counting. Scope:
//! hidden_files/v260/scope.md. Expected values are grounded in the
//! live PG19 instance used during the milestone.
use super::*;
use crate::sql::parse_statement;

fn engine() -> Engine {
    Engine::new()
}

fn run(eng: &mut Engine, sql: &str) -> Result<ExecResult, ExecError> {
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
        role: "postgres",
        read_only: false,
        default_toast_compression: crate::storage::ToastCompression::Pglz,
        notices: Vec::new(),
    };
    execute(eng, &mut ctx, &stmt)
}

fn ok(eng: &mut Engine, sql: &str) {
    match run(eng, sql) {
        Ok(_) => {}
        Err(e) => panic!("expected ok for {sql:?}, got {} {}", e.code, e.message),
    }
}

/// First cell of the first row, rendered as output text ("NULL").
fn q1(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Ok(ExecResult::Select { rows, .. }) => match rows.first().and_then(|r| r.first()) {
            Some(v) => v.to_text().unwrap_or_else(|| "NULL".to_string()),
            None => "<no rows>".to_string(),
        },
        Ok(other) => panic!("expected select for {sql:?}, got {other:?}"),
        Err(e) => panic!("expected ok for {sql:?}, got {} {}", e.code, e.message),
    }
}

fn err_code(eng: &mut Engine, sql: &str) -> String {
    match run(eng, sql) {
        Ok(_) => panic!("expected error for {sql:?}"),
        Err(e) => e.code.to_string(),
    }
}

#[test]
fn v260_ts_ddl_and_catalogs() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TEXT SEARCH TEMPLATE mytmpl (INIT = dsimple_init, LEXIZE = dsimple_lexize)",
    );
    ok(
        &mut eng,
        "CREATE TEXT SEARCH PARSER myparser (START = prsd_start, GETTOKEN = prsd_getlexeme, END = prsd_end, LEXTYPES = prsd_lextype, HEADLINE = prsd_headline)",
    );
    ok(
        &mut eng,
        "CREATE TEXT SEARCH DICTIONARY mydict (TEMPLATE = pg_catalog.simple)",
    );
    ok(
        &mut eng,
        "CREATE TEXT SEARCH CONFIGURATION mycfg (PARSER = myparser)",
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT dictname FROM pg_ts_dict WHERE dictname = 'mydict'"
        ),
        "mydict"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT cfgname FROM pg_ts_config WHERE cfgname = 'mycfg'"
        ),
        "mycfg"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT prsname FROM pg_ts_parser WHERE prsname = 'myparser'"
        ),
        "myparser"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT tmplname FROM pg_ts_template WHERE tmplname = 'mytmpl'"
        ),
        "mytmpl"
    );
    // Builtin surface: parser default 3722, dict simple 3765,
    // cfg english 3749 (synthetic snowball stand-ins).
    assert_eq!(
        q1(
            &mut eng,
            "SELECT oid FROM pg_ts_parser WHERE prsname = 'default'"
        ),
        "3722"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT oid FROM pg_ts_dict WHERE dictname = 'simple'"
        ),
        "3765"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT oid FROM pg_ts_config WHERE cfgname = 'english'"
        ),
        "3749"
    );
    // Duplicate and missing-object errors.
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TEXT SEARCH DICTIONARY mydict (TEMPLATE = simple)"
        ),
        "42P06"
    );
    assert_eq!(
        err_code(
            &mut eng,
            "CREATE TEXT SEARCH DICTIONARY d2 (TEMPLATE = nosuch)"
        ),
        "42704"
    );
    assert_eq!(
        err_code(&mut eng, "DROP TEXT SEARCH DICTIONARY nosuch"),
        "42704"
    );
    ok(&mut eng, "DROP TEXT SEARCH DICTIONARY mydict");
    ok(&mut eng, "DROP TEXT SEARCH CONFIGURATION mycfg");
    ok(&mut eng, "DROP TEXT SEARCH PARSER myparser");
    ok(&mut eng, "DROP TEXT SEARCH TEMPLATE mytmpl");
}

#[test]
fn v260_ts_lexize_dict_families() {
    let mut eng = engine();
    // Simple + snowball (builtin english_stem).
    assert_eq!(
        q1(&mut eng, "SELECT ts_lexize('simple', 'Hello')"),
        "{hello}"
    );
    assert_eq!(
        q1(&mut eng, "SELECT ts_lexize('english_stem', 'running')"),
        "{run}"
    );
    // A snowball stopword lexizes to NULL; an unrecognized word too.
    assert_eq!(
        q1(&mut eng, "SELECT ts_lexize('english_stem', 'the')"),
        "NULL"
    );
    // Synonym sample dictionary (trailing '*' = prefix mark).
    ok(
        &mut eng,
        "CREATE TEXT SEARCH DICTIONARY synonym (Template = synonym, Synonyms = synonym_sample)",
    );
    assert_eq!(
        q1(&mut eng, "SELECT ts_lexize('synonym', 'PoStGrEs')"),
        "{pgsql}"
    );
    assert_eq!(
        q1(&mut eng, "SELECT ts_lexize('synonym', 'Gogle')"),
        "{googl}"
    );
    // Thesaurus with the english_stem subdictionary.
    ok(
        &mut eng,
        "CREATE TEXT SEARCH DICTIONARY thesaurus (Template = thesaurus, DictFile = thesaurus_sample, Dictionary = english_stem)",
    );
    assert_eq!(q1(&mut eng, "SELECT ts_lexize('thesaurus', 'one')"), "{1}");
}

#[test]
fn v260_ispell_variants() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TEXT SEARCH DICTIONARY ispell (Template = ispell, DictFile = ispell_sample, AffFile = ispell_sample)",
    );
    assert_eq!(q1(&mut eng, "SELECT ts_lexize('ispell', 'skies')"), "{sky}");
    assert_eq!(
        q1(&mut eng, "SELECT ts_lexize('ispell', 'bookings')"),
        "{booking,book}"
    );
    // 'rebook' is not derivable: prefix re- + book needs the SFX/PFX
    // cross product the sample does not grant -> NULL (not '{}').
    assert_eq!(q1(&mut eng, "SELECT ts_lexize('ispell', 'rebook')"), "NULL");
    // Compound split: every same-variant form ANDs; variants OR.
    assert_eq!(
        q1(&mut eng, "SELECT ts_lexize('ispell', 'footballklubber')"),
        "{footballklubber,foot,ball,klubber,football,klubber}"
    );
    ok(
        &mut eng,
        "CREATE TEXT SEARCH CONFIGURATION ispell_tst (COPY = english)",
    );
    ok(
        &mut eng,
        "ALTER TEXT SEARCH CONFIGURATION ispell_tst ALTER MAPPING FOR word, numword, asciiword, hword, numhword, asciihword, hword_part, hword_numpart, hword_asciipart WITH ispell, english_stem",
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT to_tsquery('ispell_tst', 'footballklubber')"
        ),
        "'footballklubber' | 'foot' & 'ball' & 'klubber' | 'football' & 'klubber'"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT to_tsvector('ispell_tst', 'Booking the skies after rebookings for footballklubber from a foot')"
        ),
        "'ball':7 'book':1,5 'booking':1,5 'foot':7,10 'football':7 'footballklubber':7 'klubber':7 'sky':3"
    );
}

#[test]
fn v260_thesaurus_positions() {
    let mut eng = engine();
    ok(
        &mut eng,
        "CREATE TEXT SEARCH DICTIONARY synonym (Template = synonym, Synonyms = synonym_sample)",
    );
    ok(
        &mut eng,
        "CREATE TEXT SEARCH DICTIONARY thesaurus (Template = thesaurus, DictFile = thesaurus_sample, Dictionary = english_stem)",
    );
    ok(
        &mut eng,
        "CREATE TEXT SEARCH CONFIGURATION thesaurus_tst (COPY = english)",
    );
    ok(
        &mut eng,
        "ALTER TEXT SEARCH CONFIGURATION thesaurus_tst ALTER MAPPING FOR asciiword, hword_asciipart, asciihword WITH synonym, thesaurus, english_stem",
    );
    // Phrase substitutions occupy consecutive positions ('12' at 3
    // from the two-token phrase "one two", '123' at 4).
    assert_eq!(
        q1(
            &mut eng,
            "SELECT to_tsvector('thesaurus_tst', 'one postgres one two one two three one')"
        ),
        "'1':1,5 '12':3 '123':4 'pgsql':2"
    );
}

#[test]
fn v260_config_guc_default() {
    let mut eng = engine();
    // SET itself goes through the server session layer (25001 in
    // this harness); install the per-statement GUC snapshot the
    // server would install, exactly as set_config() does.
    super::rls::set_installed_guc("default_text_search_config", "simple");
    // 'running' is NOT stemmed under the simple config.
    assert_eq!(
        q1(&mut eng, "SELECT to_tsvector('running cats')"),
        "'cats':2 'running':1"
    );
    super::rls::set_installed_guc("default_text_search_config", "english");
    assert_eq!(
        q1(&mut eng, "SELECT to_tsvector('running cats')"),
        "'cat':2 'run':1"
    );
    // A user configuration installed as the default resolves
    // through the registry too.
    ok(
        &mut eng,
        "CREATE TEXT SEARCH CONFIGURATION mycfg (COPY = simple)",
    );
    super::rls::set_installed_guc("default_text_search_config", "mycfg");
    assert_eq!(
        q1(&mut eng, "SELECT to_tsvector('running cats')"),
        "'cats':2 'running':1"
    );
    // An unknown default config errors 42704 at use.
    super::rls::set_installed_guc("default_text_search_config", "nosuchcfg");
    assert_eq!(
        err_code(&mut eng, "SELECT to_tsvector('running cats')"),
        "42704"
    );
    super::rls::set_installed_guc("default_text_search_config", "english");
}

#[test]
fn v260_tsquery_legacy_crc_ordering() {
    let mut eng = engine();
    // PG's COMP_LEGACY_CRC32 is the MSB-first Sarwate hybrid, not
    // zlib crc32, and QTNodeCompare's valcrc branch is INVERTED
    // (a larger valcrc compares SMALLER). Live-PG ground truth:
    // sky < foo, foo < bar, aaa < bbb, sun > sky, city > york.
    assert_eq!(q1(&mut eng, "SELECT 'sky'::tsquery < 'foo'::tsquery"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'foo'::tsquery < 'bar'::tsquery"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'aaa'::tsquery < 'bbb'::tsquery"), "t");
    assert_eq!(q1(&mut eng, "SELECT 'bbb'::tsquery > 'ccc'::tsquery"), "f");
    assert_eq!(q1(&mut eng, "SELECT 'sun'::tsquery > 'sky'::tsquery"), "t");
    assert_eq!(
        q1(&mut eng, "SELECT 'city'::tsquery > 'york'::tsquery"),
        "t"
    );
}

#[test]
fn v260_ts_stat_positionless_entries() {
    let mut eng = engine();
    ok(&mut eng, "CREATE TABLE tsstat_t (a tsvector)");
    ok(
        &mut eng,
        "INSERT INTO tsstat_t VALUES ('qq ww zz'), ('qq ww'), ('qq:2A,4B zz:1D')",
    );
    // Position-less entries count once per document with no weight
    // filter, and not at all under a weight filter (PG
    // tsvector_op.c insertStatEntry): qq = 1 + 1 + 2 entries.
    assert_eq!(
        q1(
            &mut eng,
            "SELECT nentry FROM ts_stat('SELECT a FROM tsstat_t') WHERE word = 'qq'"
        ),
        "4"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT ndoc FROM ts_stat('SELECT a FROM tsstat_t') WHERE word = 'qq'"
        ),
        "3"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT ndoc FROM ts_stat('SELECT a FROM tsstat_t', 'AB') WHERE word = 'qq'"
        ),
        "1"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT nentry FROM ts_stat('SELECT a FROM tsstat_t', 'AB') WHERE word = 'qq'"
        ),
        "2"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT count(*) FROM ts_stat('SELECT a FROM tsstat_t', 'AB')"
        ),
        "1"
    );
}

#[test]
fn v260_tokenizer_parse_stream() {
    let mut eng = engine();
    // Host vs file label rules + URL decomposition + hword parts.
    assert_eq!(
        q1(
            &mut eng,
            "SELECT string_agg(tokid || '|' || token, ' ' ORDER BY ord) FROM (SELECT tokid, token, row_number() OVER () AS ord FROM ts_parse('default', 'efd.r www.example.com')) s"
        ),
        "19|efd.r 12|  6|www.example.com"
    );
    assert_eq!(
        q1(
            &mut eng,
            "SELECT count(*) FROM ts_parse('default', 'qwe-wer')"
        ),
        "4"
    );
    assert_eq!(
        q1(&mut eng, "SELECT count(*) FROM ts_token_type(3722)"),
        "23"
    );
    assert_eq!(
        q1(&mut eng, "SELECT (ts_token_type(3722)).tokid LIMIT 1"),
        "1"
    );
}
