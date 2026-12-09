//! v2.60: embedded text-search data files. PG reads dictionary
//! files from $SHAREDIR/tsearch_data at dictionary-INIT time; this
//! engine ships no share directory, so the files the PG regress
//! suites use (the *_sample files from src/backend/tsearch/dicts)
//! are embedded verbatim and keyed by base name.

/// (word, replacement, prefix) from synonym_sample.syn
/// (dict_synonym.c findwrd: a trailing '*' on the replacement word
/// sets TSL_PREFIX on the emitted lexeme — a prefix-search lexeme in
/// tsquery operands; the lexeme text itself drops the '*').
pub(crate) fn synonym_entries() -> Vec<(String, String, bool)> {
    let text = include_str!("ts_data/synonym_sample.syn");
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let (Some(w), Some(r)) = (parts.next(), parts.next()) {
            let (repl, prefix) = match r.strip_suffix('*') {
                Some(stripped) => (stripped.to_string(), true),
                None => (r.to_string(), false),
            };
            out.push((w.to_string(), repl, prefix));
        }
    }
    out
}

/// (phrase, [(replacement_word, marked_do_not_lexize)]) from
/// thesaurus_sample.ths (dict_thesaurus.c). Phrase words keep their
/// written form; a '?' prefix marks an optional phrase word (stored
/// without the '?', with the optional flag folded into a parallel
/// representation: we expand optionals at parse time into both
/// variants — with and without the word — longest first, which is
/// equivalent for the sample file's single optional).
pub(crate) fn thesaurus_entries() -> Vec<(Vec<String>, Vec<(String, bool)>)> {
    let text = include_str!("ts_data/thesaurus_sample.ths");
    let mut out: Vec<(Vec<String>, Vec<(String, bool)>)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((phrase_part, repl_part)) = line.split_once(':') else {
            continue;
        };
        let phrase_words: Vec<String> = phrase_part
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();
        let repl: Vec<(String, bool)> = repl_part
            .split_whitespace()
            .map(|w| match w.strip_prefix('*') {
                Some(stripped) => (stripped.to_string(), true),
                None => (w.to_string(), false),
            })
            .collect();
        // A '?' phrase word is PG's stopword wildcard slot
        // (dict_thesaurus.c: it matches any word the subdictionary
        // flags as a stop word). It is kept verbatim here; the
        // thesaurus construction in tsdict.rs compiles phrase words
        // through the subdictionary and turns '?' into a wildcard.
        out.push((phrase_words, repl));
    }
    // PG matches the LONGEST phrase first (the thesaurus is a trie;
    // longest-match wins at each position).
    out.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    out
}
